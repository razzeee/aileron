use super::{request_failure, transport::Transport};
use crate::Request;
use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) fn classify(transport: &Transport, req: &Request) -> Result<Value> {
    let response = transport.post_json(
        "/v1/systemone",
        &json!({
            "state": req.text,
            "questions": req.questions,
        }),
    )?;
    let questions = req
        .questions
        .as_ref()
        .and_then(Value::as_object)
        .ok_or_else(|| request_failure("invalid_input", "expected named questions"))?;
    let answers = &response["answers"];
    validate_answers(questions, answers)?;
    Ok(json!({"id": req.id, "result": serde_json::to_string(answers)?, "done": true}))
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Answer {
    Noul {
        noul: f64,
    },
    Choice {
        choice: String,
        probabilities: BTreeMap<String, f64>,
        confidence: f64,
    },
    Score {
        score: f64,
        probabilities: BTreeMap<String, f64>,
        confidence: f64,
        legend: BTreeMap<String, String>,
    },
}

const ROUNDING_TOLERANCE: f64 = 1e-6;

fn distribution_is_valid(probabilities: &BTreeMap<String, f64>, confidence: f64) -> bool {
    (0.0..=1.0).contains(&confidence)
        && probabilities.values().all(|p| (0.0..=1.0).contains(p))
        && (probabilities.values().sum::<f64>() - 1.0).abs() <= ROUNDING_TOLERANCE
}

impl Answer {
    fn matches_question(&self, question: &Value) -> bool {
        match self {
            Self::Noul { noul } => question["type"] == "noul" && (0.0..=1.0).contains(noul),
            Self::Choice {
                choice,
                probabilities,
                confidence,
            } => {
                let Some(labels) = question["criteria"].as_object() else {
                    return false;
                };
                question["type"] == "choice"
                    && distribution_is_valid(probabilities, *confidence)
                    && labels.len() == probabilities.len()
                    && labels.keys().all(|label| probabilities.contains_key(label))
                    && probabilities.get(choice).is_some_and(|selected| {
                        probabilities.values().all(|p| p <= selected)
                            && (*confidence <= ROUNDING_TOLERANCE
                                || probabilities.values().any(|p| p < selected))
                    })
            }
            Self::Score {
                score,
                probabilities,
                confidence,
                legend,
            } => {
                let Some(levels) = question["criteria"].as_array() else {
                    return false;
                };
                if question["type"] != "score"
                    || !distribution_is_valid(probabilities, *confidence)
                    || probabilities.len() != levels.len()
                    || legend.len() != levels.len()
                {
                    return false;
                }
                let mut expected = 0.0;
                for (index, level) in levels.iter().enumerate() {
                    let key = index.to_string();
                    let Some(probability) = probabilities.get(&key) else {
                        return false;
                    };
                    if !legend
                        .get(&key)
                        .is_some_and(|description| level == description)
                    {
                        return false;
                    }
                    expected += index as f64 * probability;
                }
                (score - expected).abs() <= ROUNDING_TOLERANCE
            }
        }
    }
}

fn validate_answers(questions: &serde_json::Map<String, Value>, answers: &Value) -> Result<()> {
    let answers = answers
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("missing System One answers"))?;
    anyhow::ensure!(
        answers.len() == questions.len(),
        "unexpected number of System One answers"
    );
    for (name, question) in questions {
        let answer = answers
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("missing answer for {name}"))?;
        let answer = Answer::deserialize(answer)?;
        anyhow::ensure!(
            answer.matches_question(question),
            "invalid System One answer for {name}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decisions_must_agree_with_their_distribution() {
        let question = json!({"type":"choice","criteria":{"a":null,"b":null}});
        let mut answer = json!({"type":"choice","choice":"a","confidence":1.0,"probabilities":{"a":1.0,"b":0.0}});
        assert!(
            Answer::deserialize(&answer)
                .unwrap()
                .matches_question(&question)
        );
        answer["choice"] = json!("unknown");
        assert!(
            !Answer::deserialize(&answer)
                .unwrap()
                .matches_question(&question)
        );
        answer["choice"] = json!("b");
        assert!(
            !Answer::deserialize(&answer)
                .unwrap()
                .matches_question(&question)
        );
        answer["probabilities"]["a"] = json!(0.0);
        assert!(
            !Answer::deserialize(&answer)
                .unwrap()
                .matches_question(&question)
        );

        answer["probabilities"] = json!({"a": 0.5, "b": 0.5});
        assert!(
            !Answer::deserialize(&answer)
                .unwrap()
                .matches_question(&question)
        );
        answer["confidence"] = json!(0.0);
        assert!(
            Answer::deserialize(&answer)
                .unwrap()
                .matches_question(&question)
        );

        let question = json!({"type":"score","criteria":["low","high"]});
        let mut answer = json!({"type":"score","score":0.75,"confidence":0.5,"legend":{"0":"low","1":"high"},"probabilities":{"0":0.25,"1":0.75}});
        assert!(
            Answer::deserialize(&answer)
                .unwrap()
                .matches_question(&question)
        );
        let mut missing_level = answer.clone();
        missing_level["probabilities"] = json!({"1": 1.0});
        missing_level["score"] = json!(1.0);
        assert!(
            !Answer::deserialize(&missing_level)
                .unwrap()
                .matches_question(&question)
        );
        answer["score"] = json!(0.0);
        assert!(
            !Answer::deserialize(&answer)
                .unwrap()
                .matches_question(&question)
        );
    }

    #[test]
    fn rejects_missing_or_out_of_domain_decisions() {
        for (question, answer) in [
            (json!({"type":"noul"}), json!({})),
            (json!({"type":"noul"}), json!({"type":"noul","noul":1.5})),
            (
                json!({"type":"choice","criteria":{"a":null,"b":null}}),
                json!({"type":"choice","choice":"c","probabilities":{"a":0.6,"b":0.4}}),
            ),
            (
                json!({"type":"score","criteria":["low","high"]}),
                json!({"type":"score","probabilities":{"0":0.5,"1":0.5}}),
            ),
        ] {
            let questions = json!({"q":question});
            assert!(
                validate_answers(questions.as_object().unwrap(), &json!({"q":answer})).is_err()
            );
        }
    }
}
