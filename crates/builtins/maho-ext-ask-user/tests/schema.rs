use maho_ext_ask_user::schema::*;
use serde_json::json;
#[test]
fn missing_wait_rejected() {
    for variant in [AskUserVariant::Codex, AskUserVariant::Claude] {
        assert!(to_canonical(variant, &json!({"questions":[]}), "r".into(), None).is_err());
    }
}
#[test]
fn required_question_flag_is_optional_boolean() {
    let claude_question = json!({"header":"Choice","question":"Proceed?","multiSelect":false,"options":[{"label":"Yes","description":"Proceed"},{"label":"No","description":"Stop"}]});
    let codex_question = json!({"id":"choice","header":"Choice","question":"Proceed?","options":[{"label":"Yes","description":"Proceed"},{"label":"No","description":"Stop"}]});
    for variant in [AskUserVariant::Codex, AskUserVariant::Claude] {
        let wait = if variant == AskUserVariant::Codex {
            "wait_for_answer"
        } else {
            "waitForAnswer"
        };
        let question = if variant == AskUserVariant::Codex {
            codex_question.clone()
        } else {
            claude_question.clone()
        };
        let mut args = json!({"questions":[question]});
        args[wait] = json!(true);
        assert!(to_canonical(variant, &args, "r".into(), None).is_ok());
        args["required"] = json!(true);
        assert!(to_canonical(variant, &args, "r".into(), None).is_ok());
        args["required"] = json!("yes");
        assert_eq!(
            to_canonical(variant, &args, "r".into(), None).unwrap_err(),
            "required must be a boolean when present"
        );
    }
}
#[test]
fn claude_generated_ids_and_required_options() {
    let question = json!({"header":" Auth ","question":" Pick? ","multiSelect":false,"options":[{"label":" A ","description":" Alpha "},{"label":"B"}]});
    let request = to_canonical(
        AskUserVariant::Claude,
        &json!({"waitForAnswer":false,"questions":[question,question]}),
        "r".into(),
        None,
    )
    .unwrap();
    assert_eq!(
        request
            .questions
            .iter()
            .map(|question| question.id.as_str())
            .collect::<Vec<_>>(),
        ["q1", "q2"]
    );
    assert_eq!(request.questions[0].options.len(), 2);
    assert_eq!(request.questions[0].options[0].label, "A");
    assert_eq!(
        request.questions[0].options[0].description.as_deref(),
        Some("Alpha")
    );
    assert_eq!(request.questions[0].header, "Auth");
    assert_eq!(request.timeout_ms, 1_800_000);
}
#[test]
fn claude_rejects_missing_or_short_options() {
    let question = json!({"header":"Auth","question":"Pick?","multiSelect":false});
    let absent = to_canonical(
        AskUserVariant::Claude,
        &json!({"waitForAnswer":true,"questions":[question.clone()]}),
        "r".into(),
        None,
    )
    .unwrap_err();
    assert_eq!(absent, "options must contain 2 to 4 items");
    let mut empty = question.clone();
    empty["options"] = json!([]);
    let empty = to_canonical(
        AskUserVariant::Claude,
        &json!({"waitForAnswer":true,"questions":[empty]}),
        "r".into(),
        None,
    )
    .unwrap_err();
    assert_eq!(empty, "options must contain 2 to 4 items");
    let mut null_options = question.clone();
    null_options["options"] = json!(null);
    assert_eq!(
        to_canonical(
            AskUserVariant::Claude,
            &json!({"waitForAnswer":true,"questions":[null_options]}),
            "r".into(),
            None,
        )
        .unwrap_err(),
        "options must be an array"
    );
    let mut wrong_type = question;
    wrong_type["options"] = json!("React");
    assert_eq!(
        to_canonical(
            AskUserVariant::Claude,
            &json!({"waitForAnswer":true,"questions":[wrong_type]}),
            "r".into(),
            None,
        )
        .unwrap_err(),
        "options must be an array"
    );
}
#[test]
fn codex_ids_options_and_multiselect() {
    let mut args = json!({"wait_for_answer":true,"questions":[{"id":"auth_2","header":"Auth","question":"Pick?","options":[{"label":" A ","description":" Alpha "},{"label":"B","description":"Beta"}]}]});
    let request = to_canonical(AskUserVariant::Codex, &args, "r".into(), Some(7)).unwrap();
    assert_eq!(request.questions[0].options[0].label, "A");
    assert!(!request.questions[0].multi_select);
    assert_eq!(request.timeout_ms, 7);
    for id in ["Auth", "_auth", "auth__2", "auth_"] {
        args["questions"][0]["id"] = json!(id);
        assert!(to_canonical(AskUserVariant::Codex, &args, "r".into(), None).is_err());
    }
}
#[test]
fn claude_bounds() {
    let question = json!({"header":"Auth","question":"Pick?","multiSelect":false,"options":[{"label":"A"},{"label":"B"}]});
    for count in [0, 5] {
        assert!(
            to_canonical(
                AskUserVariant::Claude,
                &json!({"waitForAnswer":true,"questions":vec![question.clone();count]}),
                "r".into(),
                None
            )
            .is_err()
        );
    }
    let mut args = json!({"waitForAnswer":true,"questions":[question]});
    args["questions"][0]["header"] = json!("😀😀😀😀😀😀a");
    assert!(to_canonical(AskUserVariant::Claude, &args, "r".into(), None).is_err());
}
#[test]
fn option_bounds_and_empty_headers_follow_upstream() {
    let question = json!({"header":"Auth","question":"Pick?","multiSelect":false,"options":[{"label":"A","description":"Choice"},{"label":"B","description":"Other"}]});
    for count in [1, 5] {
        let mut q = question.clone();
        q["options"] = json!(vec![json!({"label":"A","description":"Choice"}); count]);
        assert_eq!(
            to_canonical(
                AskUserVariant::Claude,
                &json!({"waitForAnswer":true,"questions":[q]}),
                "r".into(),
                None
            )
            .unwrap_err(),
            "options must contain 2 to 4 items"
        );
    }
    let mut q = question;
    q["header"] = json!("");
    assert!(
        to_canonical(
            AskUserVariant::Claude,
            &json!({"waitForAnswer":true,"questions":[q]}),
            "r".into(),
            None
        )
        .is_err()
    );
}

#[test]
fn codex_rejects_duplicate_question_ids() {
    let question = json!({"id":"choice","header":"Choice","question":"Pick?","options":[{"label":"A","description":"First"},{"label":"B","description":"Second"}]});
    let args = json!({"wait_for_answer":true,"questions":[question.clone(),question]});
    assert!(to_canonical(AskUserVariant::Codex, &args, "r".into(), None).is_err());
}

#[test]
fn canonical_variant_limits_and_option_metadata() {
    for variant in [AskUserVariant::Codex, AskUserVariant::Claude] {
        let codex = variant == AskUserVariant::Codex;
        let wait = if codex {
            "wait_for_answer"
        } else {
            "waitForAnswer"
        };
        let maximum = if codex { 3 } else { 4 };
        let question = json!({"id":"choice","header":"Choice","question":"Pick?","multiSelect":true,"options":[{"label":" A ","description":" Alpha "},{"label":"B","description":"Beta"}]});
        let mut args = json!({"questions":[question.clone()]});
        args[wait] = json!(false);
        let request = to_canonical(variant, &args, "request".into(), Some(42)).expect("canonical");
        assert_eq!(request.request_id, "request");
        assert_eq!(request.timeout_ms, 42);
        assert!(!request.wait_for_answer);
        assert!(request.questions[0].multi_select);
        assert_eq!(
            request.questions[0].options[0].description.as_deref(),
            Some("Alpha")
        );
        for count in [0, maximum + 1] {
            args["questions"] = json!(vec![question.clone(); count]);
            assert!(to_canonical(variant, &args, "r".into(), None).is_err());
        }
        args["questions"] = json!([question.clone()]);
        for count in [0, 1, maximum + 1] {
            args["questions"][0]["options"] =
                json!(vec![json!({"label":"A","description":"Alpha"}); count]);
            assert!(to_canonical(variant, &args, "r".into(), None).is_err());
        }
        args["questions"] = json!([question]);
        args["questions"][0]["options"][0]["description"] = json!("");
        let parsed = to_canonical(variant, &args, "r".into(), None);
        if codex {
            assert!(parsed.is_err());
        } else {
            assert_eq!(
                parsed.expect("optional description").questions[0].options[0].description,
                None
            );
        }
    }
}
