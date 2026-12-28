//! `ask_question`: the questions go to mhc's question dialog; the answers come back as agy lists them.

use maho_ai::utils::abort::AbortSignal;
use maho_ext_api::{
    ExtensionContext, ExtensionMode, ExtensionUiDialogOptions, Question, QuestionDelivery,
    QuestionOption, QuestionOptions, QuestionRequest, QuestionResponse, QuestionStatus,
    SettleObserver,
};
use serde::Deserialize;
use serde_json::Value;

pub const TURNED_OFF: &str = "asking the user is turned off in this session";

#[derive(Deserialize)]
struct Args {
    questions: Vec<Asked>,
}

#[derive(Deserialize)]
struct Asked {
    question: String,
    options: Vec<String>,
    #[serde(default)]
    is_multi_select: bool,
}

pub async fn ask_question(
    call_id: &str,
    ctx: &ExtensionContext,
    signal: Option<AbortSignal>,
    args: Value,
) -> Result<String, String> {
    let args: Args =
        serde_json::from_value(args).map_err(|error| format!("invalid arguments: {error}"))?;
    if args.questions.is_empty() {
        return Err("questions must not be empty".into());
    }
    let settings = ctx.get_ask_user_settings().map_err(|error| error.message)?;
    if !settings.enabled {
        return Err(TURNED_OFF.into());
    }
    if !ctx.has_ui || matches!(ctx.mode, ExtensionMode::Print | ExtensionMode::Json) {
        return Err("this session cannot ask a user".into());
    }
    let request = QuestionRequest {
        request_id: call_id.to_owned(),
        questions: args
            .questions
            .into_iter()
            .enumerate()
            .map(|(index, asked)| Question {
                id: id(index),
                header: format!("Q{}", index + 1),
                question: asked.question,
                options: asked
                    .options
                    .into_iter()
                    .map(|label| QuestionOption {
                        label,
                        description: None,
                    })
                    .collect(),
                multi_select: asked.is_multi_select,
            })
            .collect(),
        wait_for_answer: true,
        timeout_ms: 0,
    };
    let count = request.questions.len();
    let response = ctx
        .ui
        .question(
            request,
            QuestionOptions {
                dialog: ExtensionUiDialogOptions {
                    signal: signal
                        .map(|signal| SettleObserver::new(signal, "ask_question").tool_signal()),
                    ..Default::default()
                },
                on_progress: None,
                deliver: QuestionDelivery::default(),
                hard_deadline_at_ms: None,
                get_deadline_at_ms: None,
                initial_draft: None,
            },
        )
        .await
        .map_err(|error| error.message)?;
    if response.answers.is_empty() && response.status == QuestionStatus::Cancelled {
        return Ok("Questions cancelled.".into());
    }
    Ok(answers(&response, count).trim_start().to_owned())
}

fn id(index: usize) -> String {
    format!("q{}", index + 1)
}

fn answers(response: &QuestionResponse, count: usize) -> String {
    (0..count)
        .map(|index| {
            let answer = response.answers.get(&id(index)).map(|answer| {
                answer
                    .selected
                    .iter()
                    .map(String::as_str)
                    .chain(answer.text.as_deref().map(str::trim))
                    .filter(|text| !text.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ")
            });
            let answer = answer
                .filter(|answer| !answer.is_empty())
                .unwrap_or_else(|| "User Skipped".into());
            format!("\nA{}: {answer}", index + 1)
        })
        .collect()
}
