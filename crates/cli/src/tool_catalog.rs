//! Provider-neutral lazy tool definitions. Callers must pass the current authorized
//! profile on every operation; this catalog never owns a broader registry.
use modu_core::prompt::ToolSpec;
use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogMode {
    Auto,
    On,
    Off,
}

#[derive(Debug)]
pub struct ToolCatalog {
    mode: CatalogMode,
    count_threshold: usize,
    bytes_threshold: usize,
    /// Loaded deferred tools, **in load order**. `visible` appends them after
    /// the core tools in this order, so loading one more never reorders the
    /// tools already sent: the tool array is the front of the cache prefix,
    /// and inserting into its middle invalidated everything after it.
    loaded: Mutex<Vec<String>>,
}
impl ToolCatalog {
    pub fn new(mode: CatalogMode, count_threshold: usize, bytes_threshold: usize) -> Self {
        Self {
            mode,
            count_threshold: count_threshold.max(1),
            bytes_threshold: bytes_threshold.max(1),
            loaded: Mutex::new(Vec::new()),
        }
    }
    pub fn from_env() -> Self {
        let mode = match std::env::var("MODU_TOOL_CATALOG")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "off" => CatalogMode::Off,
            "on" => CatalogMode::On,
            _ => CatalogMode::Auto,
        };
        let positive = |key: &str, default| {
            std::env::var(key)
                .ok()
                .and_then(|s| s.parse::<usize>().ok())
                .filter(|n| *n > 0)
                .unwrap_or(default)
        };
        Self::new(
            mode,
            positive("MODU_TOOL_CATALOG_COUNT_THRESHOLD", 32),
            positive("MODU_TOOL_CATALOG_BYTES_THRESHOLD", 24 * 1024),
        )
    }

    fn deferred(&self, specs: &[ToolSpec]) -> bool {
        // Discovery must itself be authorized and callable.
        specs.iter().any(|s| s.name.as_ref() == "ToolSearch")
            && match self.mode {
                CatalogMode::Off => false,
                CatalogMode::On => true,
                CatalogMode::Auto => {
                    // A rich built-in profile should not flip from deferred to
                    // eager merely because its descriptions became shorter.
                    (specs.len() >= 16 && specs.iter().filter(|s| !is_core(&s.name)).count() >= 4)
                        || specs.len() > self.count_threshold
                        || specs.iter().fold(0usize, |n, s| {
                            n.saturating_add(s.name.len())
                                .saturating_add(s.description.len())
                                .saturating_add(s.schema.len())
                        }) > self.bytes_threshold
                }
            }
    }

    pub fn visible(&self, specs: &[ToolSpec]) -> Vec<ToolSpec> {
        if !self.deferred(specs) {
            return specs.to_vec();
        }
        let loaded = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
        // Always filter the caller's current allowlist, never reconstruct specs
        // from names retained by a prior (potentially broader) profile.
        let mut out: Vec<ToolSpec> = specs.iter().filter(|s| is_core(&s.name)).cloned().collect();
        for name in loaded.iter() {
            if let Some(spec) = specs
                .iter()
                .find(|s| s.name.as_ref() == name && !is_core(&s.name))
            {
                out.push(spec.clone());
            }
        }
        out
    }

    /// A user who explicitly requires a named tool should not spend a model
    /// round discovering a schema that is already authorized in this profile.
    pub fn preload_explicit(&self, specs: &[ToolSpec], request: &str) {
        self.preload_named(specs, request, false);
    }

    /// A collected task may use a shorter direct verb for a named tool.
    /// Keep ordinary top-level requests on the stricter matching path because
    /// they often embed quoted child prompts that name tools for another agent.
    pub fn preload_direct(&self, specs: &[ToolSpec], request: &str) {
        self.preload_named(specs, request, true);
    }

    fn preload_named(&self, specs: &[ToolSpec], request: &str, allow_direct: bool) {
        if !self.deferred(specs) {
            return;
        }
        let mut requested: Vec<_> = specs
            .iter()
            .filter(|spec| {
                !is_core(&spec.name) && explicitly_requires(request, &spec.name, allow_direct)
            })
            .map(|spec| spec.name.to_string())
            .collect();
        if requested.is_empty()
            && !requires_tool_discovery(request)
            && !specs.iter().any(|spec| {
                is_core(&spec.name) && explicitly_requires(request, &spec.name, allow_direct)
            })
            && let Some(name) = unique_parameter_signature(specs, request)
        {
            requested.push(name);
        }
        if requested.is_empty() {
            return;
        }
        let mut loaded = self
            .loaded
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        load_in_order(&mut loaded, requested);
    }

    /// Read-only discovery and activation. Matching uses names/descriptions, not
    /// arbitrary schema text; a successful result includes the complete schema.
    pub fn search(&self, specs: &[ToolSpec], query: &str, limit: usize) -> Result<String, String> {
        if !specs.iter().any(|s| s.name.as_ref() == "ToolSearch") {
            return Err("ToolSearch is not authorized for this profile".into());
        }
        let query = query.trim().to_lowercase();
        if query.is_empty() || query.len() > 512 {
            return Err("ToolSearch query must contain 1–512 UTF-8 bytes".into());
        }
        let terms: Vec<_> = query.split_whitespace().collect();
        let mut matches: Vec<_> = specs
            .iter()
            .enumerate()
            .filter_map(|(index, s)| {
                let name = s.name.to_lowercase();
                let description = s.description.to_lowercase();
                let exact_name_token = terms.iter().any(|term| {
                    term.trim_matches(|c: char| !c.is_alphanumeric() && c != '_') == name
                });
                if !exact_name_token
                    && !terms
                        .iter()
                        .all(|term| name.contains(term) || description.contains(term))
                {
                    return None;
                }
                let score = if name == query {
                    1000
                } else if exact_name_token {
                    500
                } else {
                    0
                } + terms.iter().filter(|term| name.contains(**term)).count() * 10;
                Some((score, index, s))
            })
            .collect();
        matches.sort_by_key(|(score, index, _)| (std::cmp::Reverse(*score), *index));
        matches.truncate(limit.clamp(1, 10));
        let tools: Result<Vec<_>, String> = matches.iter().map(|(_, _, s)| {
            let schema: serde_json::Value = serde_json::from_str(&s.schema)
                .map_err(|_| format!("Tool {} has an invalid JSON schema", s.name))?;
            if !schema.is_object() { return Err(format!("Tool {} schema must be an object", s.name)); }
            Ok(serde_json::json!({"name": s.name.as_ref(), "description": s.description.as_ref(), "input_schema": schema}))
        }).collect();
        let tools = tools?;
        let result = serde_json::json!({
            "tools": tools,
            "notice": "Returned tools are loaded for subsequent calls. Use their exact names and schemas. An empty result means no matching authorized tools; refine the query."
        }).to_string();
        let mut loaded = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
        load_in_order(
            &mut loaded,
            matches.iter().map(|(_, _, s)| s.name.to_string()),
        );
        Ok(result)
    }

    /// Short discovery hint; includes names only, never hidden schemas. Bounded
    /// even for a huge MCP catalog, and scoped to the same authorization list.
    pub fn hint(&self, specs: &[ToolSpec]) -> String {
        if !self.deferred(specs) {
            return String::new();
        }
        // This hint is stable as tools are loaded, preserving the system prefix.
        let hidden: Vec<_> = specs.iter().filter(|s| !is_core(&s.name)).collect();
        if hidden.is_empty() {
            return String::new();
        }
        let mut names = String::new();
        for spec in hidden.iter().take(32) {
            let name: String = spec
                .name
                .chars()
                .filter(|c| !c.is_control())
                .take(64)
                .collect();
            if names.len() + name.len() > 1500 {
                break;
            }
            if !names.is_empty() {
                names.push_str(", ");
            }
            names.push_str(&name);
        }
        format!(
            "{} additional authorized tools are available through ToolSearch. Search by name or capability to load full schemas before calling them. Catalog names (possibly partial): {}.",
            hidden.len(),
            names
        )
    }
}

fn requires_tool_discovery(request: &str) -> bool {
    let lower = request.to_lowercase();
    [
        "先查询当前可用的工具",
        "先搜索可用工具",
        "先检索可用工具",
        "先用工具搜索",
        "first search available tools",
        "search available tools first",
        "first discover available tools",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

/// A full signature is stronger evidence than a capability word in prose.
/// Only preload one authorized specialist when the supplied fields identify it
/// unambiguously. Two fields suffice only when both belong to no other
/// authorized tool; the original three-field path stays available otherwise.
fn unique_parameter_signature(specs: &[ToolSpec], request: &str) -> Option<String> {
    let mut field_owners = BTreeMap::<String, usize>::new();
    for spec in specs {
        if let Ok(schema) = serde_json::from_str::<serde_json::Value>(&spec.schema)
            && let Some(properties) = schema.get("properties").and_then(|value| value.as_object())
        {
            for key in properties.keys() {
                *field_owners.entry(key.clone()).or_default() += 1;
            }
        }
    }
    let mut matched = None;
    for spec in specs
        .iter()
        .filter(|spec| !is_core(&spec.name) && !explicitly_forbids(request, &spec.name))
    {
        let Ok(schema) = serde_json::from_str::<serde_json::Value>(&spec.schema) else {
            continue;
        };
        let Some(properties) = schema.get("properties").and_then(|value| value.as_object()) else {
            continue;
        };
        let hits: Vec<_> = properties
            .keys()
            .filter(|key| parameter_assignment_present(request, key))
            .collect();
        let original_signature = hits.len() >= 3 && hits.len() * 2 >= properties.len();
        let distinctive_pair = hits
            .iter()
            .filter(|key| field_owners.get(key.as_str()) == Some(&1))
            .take(2)
            .count()
            == 2;
        if !original_signature && !distinctive_pair {
            continue;
        }
        if matched.is_some() {
            return None;
        }
        matched = Some(spec.name.to_string());
    }
    matched
}

const TOOL_NAME_MODIFIERS: [&str; 11] = [
    "现有的",
    "提供的",
    "内置的",
    "已有的",
    "指定的",
    "名为",
    "the",
    "provided",
    "existing",
    "built-in",
    "named",
];

fn explicitly_forbids(request: &str, name: &str) -> bool {
    let lower = request.to_lowercase();
    let needle = name.to_lowercase();
    lower.match_indices(&needle).any(|(start, _)| {
        let after = lower.as_bytes().get(start + needle.len()).copied();
        if after.is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_') {
            return false;
        }
        let mut before = lower[..start].trim_end();
        for _ in 0..=2 {
            if [
                "不用",
                "不要用",
                "禁止用",
                "禁用",
                "不要调用",
                "不调用",
                "禁止使用",
                "不要使用",
                "无需使用",
                "do not use",
                "don't use",
                "never use",
                "without",
            ]
            .iter()
            .any(|prefix| before.ends_with(prefix))
            {
                return true;
            }
            let Some(stripped) = TOOL_NAME_MODIFIERS
                .iter()
                .find_map(|modifier| before.strip_suffix(modifier))
            else {
                break;
            };
            before = stripped.trim_end();
        }
        false
    })
}

fn parameter_assignment_present(request: &str, key: &str) -> bool {
    request.match_indices(key).any(|(start, _)| {
        let bytes = request.as_bytes();
        if start > 0 && matches!(bytes[start - 1], b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_') {
            return false;
        }
        let mut end = start + key.len();
        if matches!(bytes.get(end), Some(b'\'' | b'"')) {
            end += 1;
        }
        while bytes.get(end).is_some_and(u8::is_ascii_whitespace) {
            end += 1;
        }
        matches!(bytes.get(end), Some(b'=' | b':'))
    })
}

fn load_in_order(loaded: &mut Vec<String>, names: impl IntoIterator<Item = String>) {
    for name in names {
        if !loaded.contains(&name) {
            loaded.push(name);
        }
    }
}

fn is_core(name: &str) -> bool {
    matches!(
        name,
        "Read"
            | "ReadMany"
            | "Search"
            | "Glob"
            | "Edit"
            | "Write"
            | "Bash"
            | "Process"
            | "Task"
            | "TaskControl"
            | "ToolSearch"
            | "UpdatePlan"
            | "RunActions"
            | "AskQuestion"
    )
}

fn explicitly_requires(request: &str, name: &str, allow_direct: bool) -> bool {
    let lower = request.to_ascii_lowercase();
    let needle = name.to_ascii_lowercase();
    let prompts = [
        "必须实际调用",
        "必须实际使用",
        "必须调用",
        "必须使用",
        "必须用",
        "请调用",
        "请使用",
        "请用",
        "must actually call",
        "must actually use",
        "must call",
        "must use",
        "please call",
        "please use",
    ];
    let negated_direct = [
        "不用",
        "不要用",
        "禁止用",
        "禁用",
        "无需用",
        "无须用",
        "不必用",
        "别用",
        "切勿用",
        "不可用",
        "不能用",
        "不使用",
        "不要使用",
        "禁止使用",
        "无需使用",
        "无须使用",
        "不必使用",
        "避免使用",
        "暂不使用",
        "不调用",
        "不要调用",
    ];
    lower.match_indices(&needle).any(|(start, _)| {
        let after = lower.as_bytes().get(start + needle.len()).copied();
        if after.is_some_and(|byte| byte.is_ascii_alphanumeric() || byte == b'_') {
            return false;
        }
        let mut before = lower[..start].trim_end();
        for _ in 0..=2 {
            if prompts.iter().any(|prompt| before.ends_with(prompt))
                || (allow_direct
                    && !negated_direct.iter().any(|prefix| before.ends_with(prefix))
                    && ["使用", "调用", "用"]
                        .iter()
                        .any(|verb| before.ends_with(verb)))
            {
                return true;
            }
            let Some(stripped) = TOOL_NAME_MODIFIERS
                .iter()
                .find_map(|modifier| before.strip_suffix(modifier))
            else {
                break;
            };
            before = stripped.trim_end();
        }
        false
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn specs() -> Vec<ToolSpec> {
        vec![
            ToolSpec::new("Read", "Read a file", "{}"),
            ToolSpec::new("ToolSearch", "Discover tools", "{}"),
            ToolSpec::new(
                "DatabaseQuery",
                "Query database rows",
                r#"{"type":"object","properties":{"sql":{"type":"string"}}}"#,
            ),
        ]
    }
    #[test]
    fn large_catalog_exposes_core_but_defers_specialized_schemas() {
        let c = ToolCatalog::new(CatalogMode::Auto, 2, usize::MAX);
        let visible = c.visible(&specs());
        assert_eq!(
            visible.iter().map(|s| s.name.as_ref()).collect::<Vec<_>>(),
            ["Read", "ToolSearch"]
        );
    }
    #[test]
    fn full_profile_stays_deferred_when_tool_descriptions_get_shorter() {
        let all: Vec<_> = modu_tools::ToolProfile::Full
            .allowed()
            .iter()
            .map(|tool| {
                let mut spec = tool.spec();
                spec.description = "".into();
                spec
            })
            .collect();
        let bytes: usize = all
            .iter()
            .map(|tool| tool.name.len() + tool.description.len() + tool.schema.len())
            .sum();
        assert!(bytes < 24 * 1024, "expected to exercise the size boundary");
        let catalog = ToolCatalog::new(CatalogMode::Auto, 32, 24 * 1024);
        let visible = catalog.visible(&all);
        assert!(visible.iter().any(|tool| tool.name.as_ref() == "Read"));
        assert!(
            visible
                .iter()
                .any(|tool| tool.name.as_ref() == "ToolSearch")
        );
        assert!(!visible.iter().any(|tool| tool.name.as_ref() == "Verify"));
        assert!(
            !visible
                .iter()
                .any(|tool| tool.name.as_ref() == "RunWorkflow")
        );
        let limited: Vec<_> = modu_tools::ToolProfile::ReadShell
            .allowed()
            .iter()
            .map(|tool| tool.spec())
            .collect();
        assert_eq!(catalog.visible(&limited), limited);
    }
    #[test]
    fn search_returns_full_schema_and_activates_in_original_order() {
        let c = ToolCatalog::new(CatalogMode::On, 1, 1);
        let all = specs();
        let result: serde_json::Value =
            serde_json::from_str(&c.search(&all, "database", 2).unwrap()).unwrap();
        assert_eq!(result["tools"][0]["name"], "DatabaseQuery");
        assert_eq!(
            result["tools"][0]["input_schema"]["properties"]["sql"]["type"],
            "string"
        );
        assert_eq!(c.visible(&all), all);
        assert!(c.hint(&all).contains("DatabaseQuery"));
        assert_eq!(
            c.search(&all, "database", 2).unwrap(),
            c.search(&all, "database", 2).unwrap()
        );
    }
    #[test]
    fn explicitly_required_authorized_tool_is_available_before_first_request() {
        let all = vec![
            ToolSpec::new("Read", "Read", "{}"),
            ToolSpec::new("ToolSearch", "Discover", "{}"),
            ToolSpec::new("RunWorkflow", "Run a DAG", "{}"),
        ];
        let catalog = ToolCatalog::new(CatalogMode::On, 1, 1);
        assert!(
            !catalog
                .visible(&all)
                .iter()
                .any(|s| s.name.as_ref() == "RunWorkflow")
        );
        catalog.preload_explicit(&all, "必须实际调用RunWorkflow，并提交任务DAG");
        assert!(
            catalog
                .visible(&all)
                .iter()
                .any(|s| s.name.as_ref() == "RunWorkflow")
        );
        let use_catalog = ToolCatalog::new(CatalogMode::On, 1, 1);
        use_catalog.preload_explicit(&all, "必须实际使用 RunWorkflow 完成任务DAG");
        assert!(
            use_catalog
                .visible(&all)
                .iter()
                .any(|s| s.name.as_ref() == "RunWorkflow")
        );
        let english_catalog = ToolCatalog::new(CatalogMode::On, 1, 1);
        english_catalog.preload_explicit(&all, "must actually use RunWorkflow for this DAG");
        assert!(
            english_catalog
                .visible(&all)
                .iter()
                .any(|s| s.name.as_ref() == "RunWorkflow")
        );
    }

    #[test]
    fn explicit_tool_with_common_modifier_is_preloaded() {
        let all = vec![
            ToolSpec::new("ToolSearch", "Discover", "{}"),
            ToolSpec::new("Verify", "Run declared checks", "{}"),
        ];
        for request in [
            "请使用现有的 Verify 工具执行输入校验",
            "必须调用提供的 Verify 进行校验",
            "请用内置的 Verify 工具执行输入校验",
            "must use the Verify tool for validation",
            "please use the Verify tool for validation",
        ] {
            let catalog = ToolCatalog::new(CatalogMode::On, 1, 1);
            catalog.preload_explicit(&all, request);
            assert!(
                catalog
                    .visible(&all)
                    .iter()
                    .any(|spec| spec.name.as_ref() == "Verify"),
                "{request}"
            );
        }
        for request in [
            "不要使用现有的 Verify 工具",
            "不要用内置的 Verify 工具",
            "Verify 工具是否可用",
            "子任务prompt：用现有的 Verify 执行输入校验",
        ] {
            let catalog = ToolCatalog::new(CatalogMode::On, 1, 1);
            catalog.preload_explicit(&all, request);
            assert!(
                !catalog
                    .visible(&all)
                    .iter()
                    .any(|spec| spec.name.as_ref() == "Verify"),
                "{request}"
            );
        }
    }

    #[test]
    fn explicit_preload_respects_negation_and_current_authorization() {
        let all = vec![
            ToolSpec::new("ToolSearch", "Discover", "{}"),
            ToolSpec::new("RunWorkflow", "Run a DAG", "{}"),
        ];
        for request in [
            "不要调用RunWorkflow",
            "do not use RunWorkflow",
            "RunWorkflow 可用吗",
            "必须实际调用RunWorkflowOther",
        ] {
            let catalog = ToolCatalog::new(CatalogMode::On, 1, 1);
            catalog.preload_explicit(&all, request);
            assert!(
                !catalog
                    .visible(&all)
                    .iter()
                    .any(|s| s.name.as_ref() == "RunWorkflow"),
                "{request}"
            );
        }
        let catalog = ToolCatalog::new(CatalogMode::On, 1, 1);
        catalog.preload_explicit(&all[..1], "必须实际调用RunWorkflow");
        assert!(
            !catalog
                .visible(&all[..1])
                .iter()
                .any(|s| s.name.as_ref() == "RunWorkflow")
        );
    }
    #[test]
    fn direct_preload_is_opt_in_and_respects_negation_and_authorization() {
        let all = vec![
            ToolSpec::new("ToolSearch", "Discover", "{}"),
            ToolSpec::new("Verify", "Run declared checks", "{}"),
        ];
        let parent = ToolCatalog::new(CatalogMode::On, 1, 1);
        parent.preload_explicit(&all, "子任务prompt：用Verify执行输入校验");
        assert!(
            !parent
                .visible(&all)
                .iter()
                .any(|spec| spec.name.as_ref() == "Verify")
        );
        for request in ["用Verify执行输入测试", "使用 Verify 校验输入"] {
            let child = ToolCatalog::new(CatalogMode::On, 1, 1);
            child.preload_direct(&all, request);
            assert!(
                child
                    .visible(&all)
                    .iter()
                    .any(|spec| spec.name.as_ref() == "Verify")
            );
        }
        for request in [
            "不要用Verify",
            "不用Verify",
            "禁止使用Verify",
            "无需使用Verify",
            "Verify 可用吗",
            "用VerifyOther执行",
        ] {
            let child = ToolCatalog::new(CatalogMode::On, 1, 1);
            child.preload_direct(&all, request);
            assert!(
                !child
                    .visible(&all)
                    .iter()
                    .any(|spec| spec.name.as_ref() == "Verify")
            );
        }
        let unauthorized = ToolCatalog::new(CatalogMode::On, 1, 1);
        unauthorized.preload_direct(&all[..1], "用Verify执行输入测试");
        assert!(
            !unauthorized
                .visible(&all[..1])
                .iter()
                .any(|spec| spec.name.as_ref() == "Verify")
        );
    }

    #[test]
    fn unique_parameter_signature_preloads_one_authorized_specialist() {
        let all = vec![
            ToolSpec::new("Read", "Read", "{}"),
            ToolSpec::new("ToolSearch", "Discover", "{}"),
            ToolSpec::new("Task", "Spawn a child", "{}"),
            ToolSpec::new(
                "Verify",
                "Run reusable checks",
                r#"{"type":"object","properties":{"command":{"type":"string"},"inputs":{"type":"array"},"outputs":{"type":"array"},"toolchain":{"type":"array"},"timeout_seconds":{"type":"integer"},"reuse":{"type":"boolean"}}}"#,
            ),
            ToolSpec::new(
                "CodeIntel",
                "Query local code intelligence",
                r#"{"type":"object","properties":{"action":{"type":"string"},"path":{"type":"string"},"language":{"type":"string"}}}"#,
            ),
        ];
        let catalog = ToolCatalog::new(CatalogMode::On, 1, 1);
        catalog.preload_explicit(
            &all,
            "Run the built-in reusable check with command='python -m unittest', inputs=['app'], outputs=[], toolchain=['python']",
        );
        let visible: Vec<_> = catalog
            .visible(&all)
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        assert_eq!(visible, ["Read", "ToolSearch", "Task", "Verify"]);

        let vague = ToolCatalog::new(CatalogMode::On, 1, 1);
        vague.preload_explicit(&all, "Run a command to check the app");
        assert_eq!(vague.visible(&all).len(), 3);

        let parent = ToolCatalog::new(CatalogMode::On, 1, 1);
        parent.preload_explicit(
            &all,
            "必须实际调用Task，子任务prompt：command='python', inputs=['app'], outputs=[], toolchain=['python']",
        );
        assert_eq!(parent.visible(&all).len(), 3);

        let forbidden = ToolCatalog::new(CatalogMode::On, 1, 1);
        forbidden.preload_explicit(
            &all,
            "Do not use Verify. Parameters are command='python', inputs=[], outputs=[], toolchain=['python']",
        );
        assert_eq!(forbidden.visible(&all).len(), 3);

        let forbidden_with_modifier = ToolCatalog::new(CatalogMode::On, 1, 1);
        forbidden_with_modifier.preload_explicit(
            &all,
            "不要使用现有的 Verify。参数：command='python', inputs=[], outputs=[], toolchain=['python']",
        );
        assert_eq!(forbidden_with_modifier.visible(&all).len(), 3);

        let discovery_first = ToolCatalog::new(CatalogMode::On, 1, 1);
        discovery_first.preload_explicit(
            &all,
            "先查询当前可用的工具，再运行 command='python', inputs=[], outputs=[], toolchain=['python']",
        );
        assert_eq!(discovery_first.visible(&all).len(), 3);

        let restricted = ToolCatalog::new(CatalogMode::On, 1, 1);
        restricted.preload_explicit(
            &all[..2],
            "command='python', inputs=[], outputs=[], toolchain=['python']",
        );
        assert_eq!(restricted.visible(&all[..2]).len(), 2);

        let mut ambiguous_specs = all.clone();
        ambiguous_specs.push(ToolSpec::new(
            "OtherVerifier",
            "Another verification backend",
            r#"{"type":"object","properties":{"command":{},"inputs":{},"outputs":{},"toolchain":{}}}"#,
        ));
        let ambiguous = ToolCatalog::new(CatalogMode::On, 1, 1);
        ambiguous.preload_explicit(
            &ambiguous_specs,
            r#"{"command":"python","inputs":[],"outputs":[],"toolchain":["python"]}"#,
        );
        assert_eq!(ambiguous.visible(&ambiguous_specs).len(), 3);

        let sparse = ToolCatalog::new(CatalogMode::On, 1, 1);
        sparse.preload_explicit(
            &all,
            "Run the reusable check; inputs=['app'], toolchain=['python']; no output files",
        );
        assert!(
            sparse
                .visible(&all)
                .iter()
                .any(|spec| spec.name.as_ref() == "Verify")
        );

        let mut with_shared_command = all.clone();
        with_shared_command.push(ToolSpec::new(
            "ShellRunner",
            "Run a command",
            r#"{"type":"object","properties":{"command":{}}}"#,
        ));
        let generic_pair = ToolCatalog::new(CatalogMode::On, 1, 1);
        generic_pair.preload_explicit(&with_shared_command, "command='python', inputs=['app']");
        assert!(
            !generic_pair
                .visible(&with_shared_command)
                .iter()
                .any(|spec| spec.name.as_ref() == "Verify")
        );

        let mut shared_fields = all.clone();
        shared_fields.push(ToolSpec::new(
            "OtherVerifier",
            "Another verifier",
            r#"{"type":"object","properties":{"inputs":{},"toolchain":{}}}"#,
        ));
        let ambiguous_pair = ToolCatalog::new(CatalogMode::On, 1, 1);
        ambiguous_pair.preload_explicit(&shared_fields, "inputs=['app'], toolchain=['python']");
        assert_eq!(ambiguous_pair.visible(&shared_fields).len(), 3);
    }
    #[test]
    fn exact_tool_name_in_verbose_query_activates_that_authorized_tool() {
        let c = ToolCatalog::new(CatalogMode::On, 1, 1);
        let all = specs();
        let result: serde_json::Value = serde_json::from_str(
            &c.search(
                &all,
                "DatabaseQuery execute DAG tasks and reuse identity",
                2,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(result["tools"][0]["name"], "DatabaseQuery");
        assert_eq!(result["tools"].as_array().unwrap().len(), 1);
        assert_eq!(c.visible(&all), all);
    }
    #[test]
    fn loaded_names_do_not_bypass_changed_profile_permissions() {
        let c = ToolCatalog::new(CatalogMode::On, 1, 1);
        let all = specs();
        c.search(&all, "database", 1).unwrap();
        let restricted = &all[..2];
        assert_eq!(c.visible(restricted), restricted);
        assert!(
            !c.search(restricted, "database", 10)
                .unwrap()
                .contains("DatabaseQuery")
        );
        assert!(!c.hint(restricted).contains("DatabaseQuery"));
        assert!(c.search(&all[..1], "Read", 1).is_err());
    }
    #[test]
    fn small_off_and_no_discovery_catalogs_remain_complete() {
        let all = specs();
        assert_eq!(
            ToolCatalog::new(CatalogMode::Auto, 3, usize::MAX).visible(&all),
            all
        );
        assert_eq!(ToolCatalog::new(CatalogMode::Off, 1, 1).visible(&all), all);
        let without_search = vec![all[0].clone(), all[2].clone()];
        assert_eq!(
            ToolCatalog::new(CatalogMode::On, 1, 1).visible(&without_search),
            without_search
        );
        assert_eq!(
            ToolCatalog::new(CatalogMode::Auto, 100, 1)
                .visible(&all)
                .len(),
            2
        );
    }
    #[test]
    fn bounded_search_rejects_invalid_input_and_invalid_schema_without_activation() {
        let c = ToolCatalog::new(CatalogMode::On, 1, 1);
        let mut all = specs();
        all.push(ToolSpec::new("DatabaseBroken", "database", "invalid"));
        assert!(c.search(&all, " ", 1).is_err());
        assert!(c.search(&all, &"x".repeat(513), 1).is_err());
        assert!(c.search(&all, "database", 10).is_err());
        assert_eq!(c.visible(&all).len(), 2);
        all.pop();
        for n in 0..20 {
            all.push(ToolSpec::new(format!("Lookup{n}"), "look up records", "{}"));
        }
        let result: serde_json::Value =
            serde_json::from_str(&c.search(&all, "lookup", 100).unwrap()).unwrap();
        assert_eq!(result["tools"].as_array().unwrap().len(), 10);
        let result: serde_json::Value =
            serde_json::from_str(&c.search(&all, "Lookup19", 0).unwrap()).unwrap();
        assert_eq!(result["tools"].as_array().unwrap().len(), 1);
        assert_eq!(result["tools"][0]["name"], "Lookup19");
    }
    #[test]
    fn hint_is_bounded_and_includes_discovery_route() {
        let c = ToolCatalog::new(CatalogMode::On, 1, 1);
        let mut all = specs();
        for n in 0..100 {
            all.push(ToolSpec::new(
                format!("LongTool{n}{}", "x".repeat(100)),
                "description",
                "{}",
            ));
        }
        let hint = c.hint(&all);
        assert!(hint.contains("ToolSearch") && hint.contains("DatabaseQuery"));
        assert!(hint.len() < 1800);
    }
}

#[cfg(test)]
mod order_tests {
    use super::*;

    #[test]
    fn loading_a_tool_appends_it_and_never_reorders_earlier_ones() {
        let catalog = ToolCatalog::new(CatalogMode::On, 32, 24 * 1024);
        let spec = |name: &str| ToolSpec::new(name, "d", "{}");
        let specs = vec![
            spec("Read"),
            spec("WebFetch"),
            spec("ToolSearch"),
            spec("CodeIntel"),
            spec("Verify"),
        ];
        let names = |v: Vec<ToolSpec>| v.iter().map(|s| s.name.to_string()).collect::<Vec<_>>();
        assert_eq!(names(catalog.visible(&specs)), ["Read", "ToolSearch"]);
        catalog.search(&specs, "Verify", 1).unwrap();
        let first = names(catalog.visible(&specs));
        assert_eq!(first.last().map(String::as_str), Some("Verify"));
        // WebFetch sits before Verify in the registry; loading it later must
        // still go to the end, leaving the earlier prefix byte-identical.
        load_in_order(
            &mut catalog.loaded.lock().unwrap(),
            ["WebFetch".to_string()],
        );
        let second = names(catalog.visible(&specs));
        assert_eq!(&second[..first.len()], &first[..]);
        assert_eq!(second.last().map(String::as_str), Some("WebFetch"));
    }
}
