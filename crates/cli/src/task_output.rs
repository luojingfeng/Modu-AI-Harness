//! Full child output lives in owner-only artifacts, not repeatedly in prompts.
use std::io::{Read, Write};
use std::path::PathBuf;

/// Optional final-result contract. These fields carry evidence, never authority
/// to declare a running task complete or bypass host verification.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaskResult {
    #[serde(deserialize_with = "deserialize_task_result_version")]
    pub version: u32,
    pub conclusion: String,
    pub files: Vec<String>,
    pub evidence: Vec<String>,
    pub verification: Vec<VerificationRef>,
    pub artifacts: Vec<String>,
    pub unfinished: Vec<String>,
}

fn deserialize_task_result_version<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Version {
        Number(u32),
        Text(String),
    }
    // Some providers quote the schema version. Accept only its exact known
    // spelling; retain the typed schema (including duplicate-field rejection).
    match <Version as serde::Deserialize>::deserialize(deserializer)? {
        Version::Number(value) => Ok(value),
        Version::Text(value) if value == "1" => Ok(1),
        Version::Text(_) => Err(serde::de::Error::custom(
            "TaskResult version must be integer 1 or the exact string \"1\"",
        )),
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VerificationRef {
    pub id: String,
    pub input_version: String,
}
impl TaskResult {
    pub fn parse(text: &str) -> Result<Self, String> {
        if text.len() > 64 * 1024 {
            return Err("TaskResult exceeds 64 KiB".into());
        }
        let text = text.trim();
        let text = text
            .strip_prefix("```json")
            .and_then(|s| s.strip_suffix("```"))
            .unwrap_or(text)
            .trim();
        let result: Self =
            serde_json::from_str(text).map_err(|e| format!("invalid TaskResult: {e}"))?;
        if result.version != 1 || result.conclusion.trim().is_empty() {
            return Err("TaskResult requires version 1 and a nonempty conclusion".into());
        }
        if result
            .files
            .iter()
            .chain(&result.evidence)
            .chain(&result.artifacts)
            .chain(&result.unfinished)
            .any(|s| s.trim().is_empty())
        {
            return Err("TaskResult list entries must be nonempty".into());
        }
        if result.verification.iter().any(|v| {
            v.id.len() != 64
                || !v.id.bytes().all(|b| b.is_ascii_hexdigit())
                || v.id != v.input_version
        }) {
            return Err("TaskResult verification must name the exact Verify content fingerprint as id and input_version".into());
        }
        Ok(result)
    }
}

/// Preserve both conclusions at the beginning and evidence at the end.
/// Full output remains available through the parent-owned result handle.
pub(crate) fn handoff_preview(text: &str) -> String {
    modu_core::TruncationPolicy {
        head_bytes: 2048,
        tail_bytes: 2048,
    }
    .apply(text)
    .0
}

pub(crate) struct TaskOutput {
    path: PathBuf,
    pub chars: usize,
    pub preview: String,
}
impl TaskOutput {
    pub fn save(text: &str) -> std::io::Result<Self> {
        let path =
            std::env::temp_dir().join(format!("modu-result-{}", crate::persist::new_session_id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        if let Err(error) = file
            .write_all(text.as_bytes())
            .and_then(|_| file.sync_all())
        {
            let _ = std::fs::remove_file(&path);
            return Err(error);
        }
        let (preview, _) = modu_core::TruncationPolicy {
            head_bytes: 4096,
            tail_bytes: 2048,
        }
        .apply(text);
        Ok(Self {
            path,
            chars: text.chars().count(),
            preview,
        })
    }
    /// Read a Unicode character range without materializing the whole artifact.
    pub fn read(&self, offset: usize, limit: usize) -> std::io::Result<String> {
        let mut file = std::fs::File::open(&self.path)?;
        let mut carry = Vec::with_capacity(8196);
        let mut buffer = [0u8; 8192];
        let mut skipped = 0usize;
        let mut taken = 0usize;
        let mut output = String::new();
        loop {
            let n = file.read(&mut buffer)?;
            carry.extend_from_slice(&buffer[..n]);
            let valid = match std::str::from_utf8(&carry) {
                Ok(s) => s.len(),
                Err(error) if error.error_len().is_none() && n > 0 => error.valid_up_to(),
                Err(error) => {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, error));
                }
            };
            for c in std::str::from_utf8(&carry[..valid])
                .expect("validated UTF-8")
                .chars()
            {
                if skipped < offset {
                    skipped += 1;
                    continue;
                }
                if taken >= limit {
                    return Ok(output);
                }
                output.push(c);
                taken += 1;
            }
            carry.drain(..valid);
            if n == 0 || taken >= limit {
                return Ok(output);
            }
        }
    }
}
impl Drop for TaskOutput {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quoted_task_result_version_is_canonical_but_other_schema_errors_are_rejected() {
        let valid = serde_json::json!({"version":"1","conclusion":"review complete; quantities not approved",
            "files":[],"evidence":["source remains partial"],"verification":[],"artifacts":[],"unfinished":[]});
        let result = TaskResult::parse(&valid.to_string()).expect("quoted v1 is unambiguous");
        assert_eq!(result.version, 1);
        assert_eq!(serde_json::to_value(result).unwrap()["version"], 1);
        for version in [
            serde_json::json!(null),
            serde_json::json!(true),
            serde_json::json!(1.0),
            serde_json::json!(0),
            serde_json::json!(2),
            serde_json::json!(-1),
            serde_json::json!("01"),
            serde_json::json!("1.0"),
            serde_json::json!(" 1"),
            serde_json::json!("1 "),
            serde_json::json!("2"),
            serde_json::json!([]),
        ] {
            let mut invalid = valid.clone();
            invalid["version"] = version;
            assert!(
                TaskResult::parse(&invalid.to_string()).is_err(),
                "{invalid}"
            );
        }
        for field in ["complete", "status"] {
            let mut invalid = valid.clone();
            invalid[field] = serde_json::json!(true);
            assert!(TaskResult::parse(&invalid.to_string()).is_err());
        }
        let mut invalid = valid.clone();
        invalid.as_object_mut().unwrap().remove("version");
        assert!(TaskResult::parse(&invalid.to_string()).is_err());
        let duplicate = valid.to_string().replacen("{", "{\"version\":1,", 1);
        assert!(TaskResult::parse(&duplicate).is_err());
    }

    #[test]
    fn handoff_retains_tail_and_contract_rejects_fabricated_completion() {
        let text = format!("CONCLUSION{}TAIL_EVIDENCE", "中间".repeat(3000));
        let preview = handoff_preview(&text);
        assert!(preview.starts_with("CONCLUSION") && preview.ends_with("TAIL_EVIDENCE"));
        let valid = serde_json::json!({"version":1,"conclusion":"done","files":[],"evidence":[],"verification":[],"artifacts":[],"unfinished":[]});
        assert!(TaskResult::parse(&valid.to_string()).is_ok());
        let mut invalid = valid.clone();
        invalid["complete"] = true.into();
        assert!(TaskResult::parse(&invalid.to_string()).is_err());
        invalid = valid;
        invalid["verification"] =
            serde_json::json!([{"id":"a".repeat(64),"input_version":"b".repeat(64)}]);
        assert!(TaskResult::parse(&invalid.to_string()).is_err());
    }
    #[test]
    fn chunked_unicode_artifact_preserves_tail_without_whole_output_in_memory() {
        let text = format!("{}TAIL_EVIDENCE", "子代理🦀".repeat(4000));
        let output = TaskOutput::save(&text).unwrap();
        assert!(output.preview.len() < 6500);
        assert_eq!(
            output.read(7998, 12).unwrap(),
            text.chars().skip(7998).take(12).collect::<String>()
        );
        assert_eq!(
            output.read(output.chars - 13, 100).unwrap(),
            "TAIL_EVIDENCE"
        );
        let path = output.path.clone();
        drop(output);
        assert!(!path.exists());
    }
}
