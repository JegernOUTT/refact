//! Questions as an elicitation form: for each one a field with the offered answers, and a text field
//! for anything else.

use std::collections::BTreeMap;

use agent_client_protocol::v1::schema::{
    CreateElicitationRequest, CreateElicitationResponse, ElicitationAction,
    ElicitationContentValue, ElicitationFormMode, ElicitationPropertySchema, ElicitationSchema,
    ElicitationSessionScope, EnumOption, MultiSelectPropertySchema, StringPropertySchema,
};
use serde_json::{json, Value};

use super::air;
use crate::client::{Form, FormAnswer, FormReply, Question, QuestionKind};
use crate::features::Features;

const YES: &str = "yes";
const NO: &str = "no";

/// The names other agents use, which clients know. They arrive sorted by name.
fn field(form: &Form, index: usize) -> String {
    let width = form.questions.len().saturating_sub(1).to_string().len();
    format!("question_{index:0width$}")
}

fn custom_field(form: &Form, index: usize) -> String {
    format!("{}_custom", field(form, index))
}

pub(super) fn request(form: &Form, features: &Features) -> CreateElicitationRequest {
    let only = form.questions.len() == 1;
    let mut properties = BTreeMap::new();
    let mut free = Vec::new();
    for (index, question) in form.questions.iter().enumerate() {
        // The message is the question already when there is just one.
        let title = (!only || question.text != form.message).then(|| question.text.clone());
        let choices = |options: &[String]| {
            let option = |option: &String| EnumOption::new(option.clone(), option.clone());
            options.iter().map(option).collect::<Vec<_>>()
        };
        let one_of = |options| {
            StringPropertySchema::new()
                .one_of(options)
                .title(title.clone())
        };
        let main: ElicitationPropertySchema = match &question.kind {
            QuestionKind::YesNo => {
                one_of(vec![EnumOption::new(YES, "Yes"), EnumOption::new(NO, "No")]).into()
            }
            QuestionKind::Single(options) => one_of(choices(options)).into(),
            QuestionKind::Multi(options) => MultiSelectPropertySchema::titled(choices(options))
                .title(title.clone())
                .into(),
            QuestionKind::Text => StringPropertySchema::new().title(title.clone()).into(),
        };
        properties.insert(field(form, index), main);
        if question.kind != QuestionKind::Text && !form.decides {
            let other = StringPropertySchema::new()
                .title("Other".to_owned())
                .meta(air::free_answer(&field(form, index), features));
            properties.insert(custom_field(form, index), other.into());
            free.push(custom_field(form, index));
        }
    }
    let mut schema = ElicitationSchema::new();
    if form.decides {
        schema.required = Some(properties.keys().cloned().collect());
    }
    schema.properties = properties;
    let scope = ElicitationSessionScope::new(form.session.to_string()).tool_call_id(
        agent_client_protocol::v1::schema::ToolCallId::new(form.tool_id.as_str()),
    );
    CreateElicitationRequest::new(
        ElicitationFormMode::new(scope, schema),
        form.message.clone(),
    )
    .meta(air::free_answers(free, features))
}

pub(super) fn reply(form: &Form, response: CreateElicitationResponse) -> FormReply {
    match response.action {
        ElicitationAction::Accept(accepted) => {
            let content = accepted.content.unwrap_or_default();
            let answers = form.questions.iter().enumerate();
            FormReply::Submitted(
                answers
                    .map(|(index, question)| answer(form, index, question, &content))
                    .collect(),
            )
        }
        ElicitationAction::Decline => FormReply::Declined,
        // An action from a later protocol decides nothing.
        _ => FormReply::Dismissed,
    }
}

/// JetBrains Air puts a free answer where the choice would be, and uses the other field for a note
/// on the choice. So whatever was not offered is an answer in the user's own words.
fn answer(
    form: &Form,
    index: usize,
    question: &Question,
    content: &BTreeMap<String, ElicitationContentValue>,
) -> FormAnswer {
    let given = content.get(&field(form, index));
    let given: Vec<String> = match given.and_then(|given| serde_json::to_value(given).ok()) {
        Some(Value::String(one)) => vec![one],
        Some(Value::Array(several)) => several
            .into_iter()
            .filter_map(|one| one.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    };
    let offered = |one: &String| match &question.kind {
        QuestionKind::YesNo => matches!(one.as_str(), YES | NO),
        QuestionKind::Single(options) | QuestionKind::Multi(options) => options.contains(one),
        QuestionKind::Text => true,
    };
    let (chosen, mut own): (Vec<_>, Vec<_>) = given
        .into_iter()
        .filter(|one| !one.trim().is_empty())
        .partition(offered);
    if let Some(ElicitationContentValue::String(text)) = content.get(&custom_field(form, index)) {
        own.push(text.clone());
    }
    own.retain(|text| !text.trim().is_empty());
    FormAnswer {
        question_id: question.id.clone(),
        answer: match (&question.kind, chosen.first()) {
            (_, None) => None,
            (QuestionKind::YesNo, Some(one)) => Some(json!(one == YES)),
            (QuestionKind::Multi(_), Some(_)) => Some(json!(chosen)),
            (_, Some(one)) => Some(json!(one)),
        },
        custom: (!own.is_empty()).then(|| own.join("\n")),
    }
}

#[cfg(test)]
mod tests {
    use agent_client_protocol::v1::schema::ElicitationAcceptAction;
    use serde_json::json;

    use super::*;

    fn question(id: &str, kind: QuestionKind) -> Question {
        Question {
            id: id.into(),
            text: format!("{id}?"),
            kind,
        }
    }

    fn form(questions: Vec<Question>) -> Form {
        Form {
            session: "chat.project".parse().unwrap(),
            tool_id: "call_1".into(),
            message: "Please answer".into(),
            questions,
            decides: false,
        }
    }

    #[test]
    fn each_question_offers_its_choices_and_a_free_answer() {
        let options = || vec!["a".to_owned(), "b".to_owned()];
        let form = form(vec![
            question("sure", QuestionKind::YesNo),
            question("one", QuestionKind::Single(options())),
            question("many", QuestionKind::Multi(options())),
            question("why", QuestionKind::Text),
        ]);
        let wire = serde_json::to_value(request(&form, &Features::default())).unwrap();
        assert!(!wire.to_string().contains("_meta"), "{wire}");
        assert_eq!(wire["mode"], "form");
        assert_eq!(wire["sessionId"], "chat.project");
        assert_eq!(wire["toolCallId"], "call_1");
        let fields = wire["requestedSchema"]["properties"].as_object().unwrap();
        let names: Vec<_> = fields.keys().map(String::as_str).collect();
        assert_eq!(
            names,
            [
                "question_0",
                "question_0_custom",
                "question_1",
                "question_1_custom",
                "question_2",
                "question_2_custom",
                "question_3",
            ]
        );
        assert_eq!(fields["question_0"]["title"], "sure?");
        assert_eq!(fields["question_0"]["oneOf"][0]["const"], "yes");
        assert_eq!(fields["question_1"]["oneOf"][1]["title"], "b");
        assert_eq!(fields["question_2"]["type"], "array");
        assert_eq!(fields["question_3"]["type"], "string");
        assert_eq!(wire["requestedSchema"].get("required"), None);
    }

    /// In other words it would be a refusal for good.
    #[test]
    fn a_decision_about_a_command_is_a_choice() {
        let options = vec!["approve".to_owned(), "reject".to_owned()];
        let mut form = form(vec![question("make", QuestionKind::Single(options))]);
        form.decides = true;
        let wire = serde_json::to_value(request(&form, &Features::default())).unwrap();
        let schema = &wire["requestedSchema"];
        assert_eq!(schema["required"], json!(["question_0"]));
        let fields = schema["properties"].as_object().unwrap();
        assert_eq!(fields.keys().collect::<Vec<_>>(), ["question_0"]);
    }

    #[test]
    fn a_free_answer_counts_wherever_the_client_puts_it() {
        let options = || vec!["a".to_owned(), "b".to_owned()];
        let form = form(vec![
            question("sure", QuestionKind::YesNo),
            question("one", QuestionKind::Single(options())),
            question("many", QuestionKind::Multi(options())),
            question("noted", QuestionKind::YesNo),
            question("both", QuestionKind::Single(options())),
        ]);
        // As JetBrains Air sends them.
        let content: BTreeMap<String, ElicitationContentValue> = serde_json::from_value(json!({
            "question_0": "maybe later",
            "question_1": "c",
            "question_2": ["a", "and c"],
            "question_3": "yes",
            "question_3_custom": "only today",
            "question_4": "c",
            "question_4_custom": "or d",
        }))
        .unwrap();
        let accepted =
            CreateElicitationResponse::new(ElicitationAcceptAction::new().content(content));
        let answer = |id: &str, answer, custom: &str| FormAnswer {
            question_id: id.into(),
            answer,
            custom: Some(custom.to_owned()),
        };
        assert_eq!(
            reply(&form, accepted),
            FormReply::Submitted(vec![
                answer("sure", None, "maybe later"),
                answer("one", None, "c"),
                answer("many", Some(json!(["a"])), "and c"),
                answer("noted", Some(json!(true)), "only today"),
                answer("both", None, "c\nor d"),
            ])
        );
    }

    #[test]
    fn answers_come_back_in_the_type_of_their_question() {
        let form = form(vec![
            question("sure", QuestionKind::YesNo),
            question("many", QuestionKind::Multi(vec!["a".into()])),
            question("skipped", QuestionKind::Text),
        ]);
        let content: BTreeMap<String, ElicitationContentValue> = serde_json::from_value(json!({
            "question_0": "no",
            "question_1": ["a"],
            "question_1_custom": "and c",
            "question_2": "",
        }))
        .unwrap();
        let accepted =
            CreateElicitationResponse::new(ElicitationAcceptAction::new().content(content));
        let answer = |id: &str, answer, custom: Option<&str>| FormAnswer {
            question_id: id.into(),
            answer,
            custom: custom.map(str::to_owned),
        };
        assert_eq!(
            reply(&form, accepted),
            FormReply::Submitted(vec![
                answer("sure", Some(json!(false)), None),
                answer("many", Some(json!(["a"])), Some("and c")),
                answer("skipped", None, None),
            ])
        );
        let action = |action| reply(&form, CreateElicitationResponse::new(action));
        assert_eq!(action(ElicitationAction::Decline), FormReply::Declined);
        assert_eq!(action(ElicitationAction::Cancel), FormReply::Dismissed);
    }
}
