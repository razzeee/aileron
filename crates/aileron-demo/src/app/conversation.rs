use super::{ChatAction, ChatEvent, ChatMessage, ChatRecovery, Session, chat_compaction::Summary};
use std::sync::Arc;

#[derive(Default)]
pub(super) struct Conversation {
    history: Vec<ChatMessage>,
    memory: Vec<String>,
    session: Option<Arc<Session>>,
    summary: Summary,
    proposal: Option<Summary>,
    pending: Option<(ChatMessage, ChatAction)>,
}

pub(super) struct ChatTurn {
    pub existing_session: Option<Arc<Session>>,
    pub memory: Vec<String>,
    pub messages: Vec<ChatMessage>,
    pub image: Option<Arc<[u8]>>,
    pub action: ChatAction,
    pub summary: Summary,
}

impl Conversation {
    pub fn submit(
        &mut self,
        text: String,
        image: Option<Arc<[u8]>>,
        action: ChatAction,
    ) -> ChatTurn {
        let draft = ChatMessage {
            role: "user".into(),
            content: if image.is_some() {
                format!("{text}\n[Attached image]")
            } else {
                text
            },
        };
        if let ChatAction::WithSummary(reviewed) = &action {
            self.proposal = Some(reviewed.clone());
        }
        self.pending = Some((draft, action.clone()));
        ChatTurn {
            existing_session: self.session.clone(),
            memory: self.memory.clone(),
            messages: self.messages().cloned().collect(),
            image,
            action,
            summary: self.summary.clone(),
        }
    }

    pub fn memory(&self) -> &[String] {
        &self.memory
    }

    pub fn messages(&self) -> impl Iterator<Item = &ChatMessage> {
        self.history
            .iter()
            .chain(self.pending.iter().map(|(draft, _)| draft))
    }

    pub fn compact_action(&self) -> ChatAction {
        self.proposal
            .clone()
            .map_or(ChatAction::Summarize, ChatAction::Review)
    }

    pub fn receive(&mut self, event: &ChatEvent) {
        match event {
            ChatEvent::SessionReady(session) => self.session = Some(session.clone()),
            ChatEvent::Draft(_) => (),
            ChatEvent::Response(response) => {
                let Some((draft, action)) = self.pending.take() else {
                    return;
                };
                self.history.push(draft);
                let answer = response.answer.trim();
                if !answer.is_empty() {
                    self.history.push(ChatMessage {
                        role: "assistant".into(),
                        content: answer.into(),
                    });
                }
                let memory = response.memory.trim();
                if !memory.is_empty() {
                    self.memory.push(memory.into());
                }
                if let ChatAction::WithSummary(summary) = action {
                    self.summary = summary;
                }
                self.proposal = None;
            }
            ChatEvent::SummaryReady(summary) => {
                self.pending = None;
                self.proposal = Some(summary.clone());
            }
            ChatEvent::ContextFull(recovery) => {
                self.pending = None;
                if *recovery != ChatRecovery::EditSummary {
                    self.proposal = None;
                }
            }
            ChatEvent::Error(_) | ChatEvent::Interrupted => self.pending = None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::GuidedChatResponse;

    #[test]
    fn retry_after_summary_commits_the_exchange_once() {
        let mut conversation = Conversation::default();
        let respond = || {
            ChatEvent::Response(GuidedChatResponse {
                answer: "answer".into(),
                memory: "remember".into(),
                _confidence: 90,
            })
        };
        conversation.submit("first".into(), None, ChatAction::Send);
        conversation.receive(&respond());

        conversation.submit("second".into(), None, ChatAction::Send);
        conversation.receive(&ChatEvent::ContextFull(ChatRecovery::CanSummarize));
        conversation.submit("second".into(), None, conversation.compact_action());
        let summary = Summary {
            text: "earlier".into(),
            covered_messages: 2,
            covered_memories: 1,
        };
        conversation.receive(&ChatEvent::SummaryReady(summary));
        let ChatAction::Review(reviewed) = conversation.compact_action() else {
            panic!("missing proposal")
        };
        let retry = conversation.submit(
            "second".into(),
            None,
            ChatAction::WithSummary(reviewed.clone()),
        );
        assert_eq!(retry.messages.len(), 3);
        conversation.receive(&ChatEvent::Interrupted);
        assert_eq!(conversation.messages().count(), 2);
        conversation.submit("second".into(), None, ChatAction::WithSummary(reviewed));
        conversation.receive(&respond());
        assert_eq!(
            conversation
                .messages()
                .map(|message| message.content.as_str())
                .collect::<Vec<_>>(),
            ["first", "answer", "second", "answer"]
        );
        let next = conversation.submit("third".into(), None, ChatAction::Send);
        assert_eq!(next.summary.text, "earlier");
        assert_eq!(next.memory, ["remember", "remember"]);
    }
}
