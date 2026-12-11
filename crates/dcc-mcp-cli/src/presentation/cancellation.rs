//! Drop an interrupted command before its caller reports process termination.

use std::future::Future;

/// Return `None` on a received interrupt, after dropping the command future.
/// Signal registration failures do not cancel an otherwise valid command.
pub async fn until_interrupt<F, C>(operation: F, interrupt: C) -> Option<F::Output>
where
    F: Future,
    C: Future<Output = std::io::Result<()>>,
{
    tokio::select! {
        biased;
        result = operation => Some(result),
        Ok(()) = interrupt => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::buddy;
    use agent_buddy_protocol::{BuddyEvent, BuddyStatus, OravPhase};

    #[tokio::test]
    async fn interrupt_finishes_pending_feedback_before_returning() {
        let (client, frames) = buddy::test_support::recording_client();
        let producer = buddy::CallProducer::new(client);
        let result = until_interrupt(
            producer.observe(
                None,
                "publish",
                buddy::DispatchTarget::app(Some("maya")),
                std::future::pending(),
            ),
            std::future::ready(Ok(())),
        )
        .await;
        assert!(result.is_none());
        let events = buddy::test_support::decode_events(&frames, 4);
        assert!(matches!(
            events[2],
            BuddyEvent::Orav {
                phase: OravPhase::Verify,
                ok: Some(false),
                ..
            }
        ));
        assert!(matches!(
            events[3],
            BuddyEvent::Status {
                status: BuddyStatus::Failed,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn completed_command_retains_its_result() {
        assert_eq!(
            until_interrupt(std::future::ready(42), std::future::pending()).await,
            Some(42)
        );
    }

    #[tokio::test]
    async fn signal_registration_failure_does_not_cancel_command() {
        let result = until_interrupt(
            async {
                tokio::task::yield_now().await;
                42
            },
            std::future::ready(Err(std::io::Error::other("signal unavailable"))),
        )
        .await;
        assert_eq!(result, Some(42));
    }
}
