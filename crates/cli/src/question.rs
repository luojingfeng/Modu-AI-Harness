//! User preferences travel independently from execution approvals, including YOLO mode.
use modu_core::prompt::ToolSpec;
use modu_protocol::{QuestionAnswer, QuestionPrompt};
use tokio::sync::oneshot;

pub const TOOL_NAME: &str = "AskUserQuestion";

#[derive(Debug)]
pub struct QuestionRequest {
    pub prompt: QuestionPrompt,
    pub respond: oneshot::Sender<QuestionAnswer>,
}

pub trait Questioner: Send + Sync {
    fn request(&self, request: QuestionRequest);
}

#[derive(Default)]
pub struct CancelAll;
impl Questioner for CancelAll {
    fn request(&self, request: QuestionRequest) {
        let _ = request.respond.send(cancelled());
    }
}

pub fn cancelled() -> QuestionAnswer {
    QuestionAnswer {
        selections: Vec::new(),
        cancelled: true,
        texts: Vec::new(),
    }
}

pub fn parse_prompt(arguments: &str) -> Result<QuestionPrompt, String> {
    let prompt: QuestionPrompt = serde_json::from_str(arguments).map_err(|e| e.to_string())?;
    validate_prompt(&prompt)?;
    Ok(prompt)
}

pub fn validate_prompt(prompt: &QuestionPrompt) -> Result<(), String> {
    if !(1..=3).contains(&prompt.questions.len()) {
        return Err("Ask 1–3 questions per request".into());
    }
    let mut ids = std::collections::HashSet::new();
    for question in &prompt.questions {
        if question.id.trim().is_empty() || !ids.insert(&question.id) {
            return Err("Question IDs must be nonempty and unique".into());
        }
        if question.question.trim().is_empty() || question.question.chars().count() > 1000 {
            return Err("Question text must contain 1–1000 characters".into());
        }
        if !(2..=9).contains(&question.options.len()) {
            return Err("Each question needs 2–9 options".into());
        }
        let mut labels = std::collections::HashSet::new();
        for option in &question.options {
            if option.label.trim().is_empty()
                || option.label.chars().count() > 200
                || option.description.chars().count() > 1000
                || !labels.insert(&option.label)
            {
                return Err("Options need distinct labels (1–200 characters), descriptions at most 1000 characters".into());
            }
        }
    }
    Ok(())
}

pub fn validate_answer(prompt: &QuestionPrompt, answer: &QuestionAnswer) -> Result<(), String> {
    if answer.cancelled {
        return if answer.selections.is_empty() {
            Ok(())
        } else {
            Err("Cancelled answers cannot select options".into())
        };
    }
    if answer.selections.len() != prompt.questions.len() {
        return Err("Answer every question before submitting".into());
    }
    for (question, selected) in prompt.questions.iter().zip(&answer.selections) {
        let distinct: std::collections::HashSet<_> = selected.iter().collect();
        if selected.is_empty()
            || (!question.multi_select && selected.len() != 1)
            || distinct.len() != selected.len()
            || selected.iter().any(|i| *i >= question.options.len())
        {
            return Err(format!("Invalid selection for {}", question.id));
        }
    }
    Ok(())
}

pub async fn ask(
    prompt: QuestionPrompt,
    questioner: &dyn Questioner,
) -> Result<QuestionAnswer, String> {
    validate_prompt(&prompt)?;
    let (respond, receive) = oneshot::channel();
    questioner.request(QuestionRequest {
        prompt: prompt.clone(),
        respond,
    });
    // User choices have no approval timeout; cancellation of the task drops this future.
    let answer = receive.await.unwrap_or_else(|_| cancelled());
    validate_answer(&prompt, &answer)?;
    Ok(answer)
}

pub fn tool_spec() -> ToolSpec {
    ToolSpec::new(TOOL_NAME,
        "Ask the user 1–3 concrete questions with selectable options. Use multi_select for multiple choices. The user may cancel. Execution approval/YOLO does not answer preferences.",
        serde_json::json!({
            "type":"object", "additionalProperties":false, "required":["questions"],
            "properties":{"questions":{"type":"array","minItems":1,"maxItems":3,
                "items":{"type":"object","additionalProperties":false,"required":["id","question","options","multi_select"],"properties":{
                    "id":{"type":"string"},"question":{"type":"string"},"multi_select":{"type":"boolean"},
                    "options":{"type":"array","minItems":2,"maxItems":9,"items":{"type":"object","additionalProperties":false,
                        "required":["label","description"],"properties":{"label":{"type":"string"},"description":{"type":"string"}}}}
                }}}}
        }).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn prompt() -> QuestionPrompt {
        parse_prompt(r#"{"questions":[{"id":"choice","question":"Choose","options":[{"label":"A","description":""},{"label":"B","description":""}],"multi_select":false}]}"#).unwrap()
    }
    #[test]
    fn invalid_requests_and_answers_are_rejected() {
        assert!(parse_prompt(r#"{"questions":[]}"#).is_err());
        let p = prompt();
        for selections in [
            vec![],
            vec![vec![]],
            vec![vec![2]],
            vec![vec![0, 1]],
            vec![vec![0, 0]],
        ] {
            assert!(
                validate_answer(
                    &p,
                    &QuestionAnswer {
                        selections,
                        cancelled: false,
                        texts: vec![]
                    }
                )
                .is_err()
            );
        }
        assert!(
            validate_answer(
                &p,
                &QuestionAnswer {
                    selections: vec![vec![1]],
                    cancelled: false,
                    texts: vec![]
                }
            )
            .is_ok()
        );
        let mut p = p;
        p.questions[0].multi_select = true;
        assert!(
            validate_answer(
                &p,
                &QuestionAnswer {
                    selections: vec![vec![0, 1]],
                    cancelled: false,
                    texts: vec![]
                }
            )
            .is_ok()
        );
    }
    #[test]
    fn malformed_question_bounds_and_duplicate_ids_are_rejected() {
        let mut p = prompt();
        p.questions.push(p.questions[0].clone());
        assert!(validate_prompt(&p).is_err());
        p.questions.truncate(1);
        p.questions[0].options.truncate(1);
        assert!(validate_prompt(&p).is_err());
        assert!(
            validate_answer(
                &prompt(),
                &QuestionAnswer {
                    selections: vec![vec![0]],
                    cancelled: true,
                    texts: vec![]
                }
            )
            .is_err()
        );
    }
    #[tokio::test]
    async fn dropped_question_channel_is_explicit_cancellation() {
        struct DropQuestion;
        impl Questioner for DropQuestion {
            fn request(&self, _request: QuestionRequest) {}
        }
        assert_eq!(ask(prompt(), &DropQuestion).await.unwrap(), cancelled());
    }
    #[tokio::test]
    async fn unavailable_channel_cancels_preferences() {
        assert_eq!(ask(prompt(), &CancelAll).await.unwrap(), cancelled());
    }
    #[tokio::test]
    async fn question_is_delivered_and_answered() {
        struct Choose;
        impl Questioner for Choose {
            fn request(&self, request: QuestionRequest) {
                assert_eq!(request.prompt.questions[0].id, "choice");
                request
                    .respond
                    .send(QuestionAnswer {
                        selections: vec![vec![1]],
                        cancelled: false,
                        texts: vec![],
                    })
                    .unwrap();
            }
        }
        assert_eq!(
            ask(prompt(), &Choose).await.unwrap().selections,
            vec![vec![1]]
        );
    }
}
