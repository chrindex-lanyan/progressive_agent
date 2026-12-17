//! Control-priority multiplexing for bounded bidirectional transports.
use tokio::sync::mpsc;

/// Read from independent bounded control and event queues, draining control
/// frames first. Both senders stay independent so an event burst cannot occupy
/// control queue capacity or delay a response behind queued notifications.
pub(crate) struct PriorityReceiver<T> {
    control: mpsc::Receiver<T>,
    events: mpsc::Receiver<T>,
    control_open: bool,
    events_open: bool,
}

impl<T> PriorityReceiver<T> {
    pub(crate) fn new(control: mpsc::Receiver<T>, events: mpsc::Receiver<T>) -> Self {
        Self {
            control,
            events,
            control_open: true,
            events_open: true,
        }
    }

    pub(crate) async fn recv(&mut self) -> Option<T> {
        loop {
            if !self.control_open && !self.events_open {
                return None;
            }
            let control_open = self.control_open;
            let events_open = self.events_open;
            tokio::select! { biased;
                frame = self.control.recv(), if control_open => match frame {
                    Some(frame) => return Some(frame),
                    None => self.control_open = false,
                },
                frame = self.events.recv(), if events_open => match frame {
                    Some(frame) => return Some(frame),
                    None => self.events_open = false,
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn control_preempts_queued_events_and_channels_close_independently() {
        let (control_tx, control_rx) = mpsc::channel(4);
        let (event_tx, event_rx) = mpsc::channel(4);
        let mut receiver = PriorityReceiver::new(control_rx, event_rx);
        for value in 0..3 {
            event_tx.send(value).await.unwrap();
        }
        control_tx.send(99).await.unwrap();
        assert_eq!(receiver.recv().await, Some(99));
        drop(control_tx);
        assert_eq!(receiver.recv().await, Some(0));
        drop(event_tx);
        assert_eq!(receiver.recv().await, Some(1));
        assert_eq!(receiver.recv().await, Some(2));
        assert_eq!(receiver.recv().await, None);
    }
}
