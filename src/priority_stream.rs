//! Control-priority multiplexing for bounded bidirectional transports.
use tokio::sync::mpsc;

/// Cap consecutive control frames so a busy control stream cannot starve the
/// event stream indefinitely while still giving control priority under load.
const CONTROL_BURST_LIMIT: usize = 4;

/// Read from independent bounded control and event queues, draining control
/// frames first. Both senders stay independent so an event burst cannot occupy
/// control queue capacity or delay a response behind queued notifications.
pub(crate) struct PriorityReceiver<T> {
    control: mpsc::Receiver<T>,
    events: mpsc::Receiver<T>,
    control_open: bool,
    events_open: bool,
    control_streak: usize,
}

impl<T> PriorityReceiver<T> {
    pub(crate) fn new(control: mpsc::Receiver<T>, events: mpsc::Receiver<T>) -> Self {
        Self {
            control,
            events,
            control_open: true,
            events_open: true,
            control_streak: 0,
        }
    }

    pub(crate) async fn recv(&mut self) -> Option<T> {
        loop {
            if !self.control_open && !self.events_open {
                return None;
            }
            let control_open = self.control_open;
            let events_open = self.events_open;
            let prefer_events = self.control_streak >= CONTROL_BURST_LIMIT && events_open;
            if prefer_events {
                tokio::select! { biased;
                    frame = self.events.recv(), if events_open => match frame {
                        Some(frame) => {
                            self.control_streak = 0;
                            return Some(frame);
                        }
                        None => self.events_open = false,
                    },
                    frame = self.control.recv(), if control_open => match frame {
                        Some(frame) => {
                            self.control_streak = self.control_streak.saturating_add(1);
                            return Some(frame);
                        }
                        None => self.control_open = false,
                    },
                }
            } else {
                tokio::select! { biased;
                    frame = self.control.recv(), if control_open => match frame {
                        Some(frame) => {
                            self.control_streak = self.control_streak.saturating_add(1);
                            return Some(frame);
                        }
                        None => self.control_open = false,
                    },
                    frame = self.events.recv(), if events_open => match frame {
                        Some(frame) => {
                            self.control_streak = 0;
                            return Some(frame);
                        }
                        None => self.events_open = false,
                    },
                }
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

    #[tokio::test]
    async fn control_preemption_is_bounded_so_events_do_not_starve() {
        let (control_tx, control_rx) = mpsc::channel(16);
        let (event_tx, event_rx) = mpsc::channel(16);
        let mut receiver = PriorityReceiver::new(control_rx, event_rx);
        for value in 0..12 {
            control_tx.send(value).await.unwrap();
        }
        event_tx.send(100).await.unwrap();
        for expected in 0..CONTROL_BURST_LIMIT {
            assert_eq!(receiver.recv().await, Some(expected));
        }
        assert_eq!(receiver.recv().await, Some(100));
        assert_eq!(receiver.recv().await, Some(CONTROL_BURST_LIMIT));
    }
}
