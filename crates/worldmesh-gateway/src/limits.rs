use std::collections::VecDeque;
use std::error::Error;
use std::num::{NonZeroU32, NonZeroUsize};
use std::time::{Duration, Instant};

use axum::extract::ws::{close_code, CloseFrame, Message, WebSocketUpgrade};
use tracing::warn;
use tungstenite::error::CapacityError;
use worldmesh_core::protocol::{ClientMsg, EntityId};
use worldmesh_core::stats;

const SECOND: Duration = Duration::from_secs(1);
const VIOLATION_WINDOW: Duration = Duration::from_secs(5);
const VIOLATIONS_TO_CLOSE: usize = 8;

/// Inbound WebSocket limits for each player connection.
#[derive(Debug, Clone, Copy)]
pub struct GatewayLimits {
    /// Maximum size in bytes of a frame or reassembled message.
    pub max_message_bytes: NonZeroUsize,
    /// Inputs admitted each server tick, based on when they arrive.
    pub max_inputs_per_tick: NonZeroU32,
    /// Game commands admitted in a rolling second.
    pub max_commands_per_second: NonZeroU32,
    /// All inbound messages admitted in a rolling second, including control messages.
    pub max_messages_per_second: NonZeroU32,
}

impl GatewayLimits {
    pub const DEFAULT: Self = Self {
        max_message_bytes: NonZeroUsize::new(64 * 1024).unwrap(),
        max_inputs_per_tick: NonZeroU32::new(32).unwrap(),
        max_commands_per_second: NonZeroU32::new(60).unwrap(),
        max_messages_per_second: NonZeroU32::new(1024).unwrap(),
    };

    pub(crate) fn apply(self, upgrade: WebSocketUpgrade) -> WebSocketUpgrade {
        let bytes = self.max_message_bytes.get();
        upgrade.max_frame_size(bytes).max_message_size(bytes)
    }
}

impl Default for GatewayLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[derive(Default)]
struct Window(VecDeque<Instant>);

impl Window {
    fn admit(&mut self, now: Instant, period: Duration, limit: usize) -> bool {
        while self
            .0
            .front()
            .is_some_and(|&at| now.duration_since(at) >= period)
        {
            self.0.pop_front();
        }
        if self.0.len() >= limit {
            return false;
        }
        self.0.push_back(now);
        true
    }
}

pub(crate) struct Traffic {
    limits: GatewayLimits,
    messages: Window,
    commands: Window,
    input_tick: u64,
    inputs: u32,
    violations: Window,
}

impl Traffic {
    pub(crate) fn new(limits: GatewayLimits) -> Self {
        Self {
            limits,
            messages: Window::default(),
            commands: Window::default(),
            input_tick: 0,
            inputs: 0,
            violations: Window::default(),
        }
    }

    /// Check the total budget before parsing. Only return accepted game messages for dispatch.
    pub(crate) fn receive(
        &mut self,
        id: EntityId,
        message: Message,
        tick: u64,
        now: Instant,
    ) -> Result<Option<ClientMsg>, CloseFrame> {
        let application_data = matches!(message, Message::Text(_) | Message::Binary(_));
        let raw = message.into_data();
        stats::WS_IN.add(raw.len());
        if !self.messages.admit(
            now,
            SECOND,
            self.limits.max_messages_per_second.get() as usize,
        ) {
            self.drop_excess(
                id,
                now,
                "messages per second",
                self.limits.max_messages_per_second,
            )?;
            return Ok(None);
        }
        if !application_data {
            return Ok(None);
        }
        let msg = match serde_json::from_slice::<ClientMsg>(&raw) {
            Ok(msg) => msg,
            Err(err) => {
                warn!(id, %err, "dropping malformed client message");
                return Ok(None);
            }
        };
        match &msg {
            ClientMsg::Input { .. } => {
                if tick != self.input_tick {
                    self.input_tick = tick;
                    self.inputs = 0;
                }
                if self.inputs >= self.limits.max_inputs_per_tick.get() {
                    self.drop_excess(id, now, "inputs per tick", self.limits.max_inputs_per_tick)?;
                    return Ok(None);
                }
                self.inputs += 1;
            }
            ClientMsg::Command { .. } => {
                let limit = self.limits.max_commands_per_second;
                if !self.commands.admit(now, SECOND, limit.get() as usize) {
                    self.drop_excess(id, now, "commands per second", limit)?;
                    return Ok(None);
                }
            }
            _ => {}
        }
        Ok(Some(msg))
    }

    fn drop_excess(
        &mut self,
        id: EntityId,
        now: Instant,
        limit: &str,
        allowed: NonZeroU32,
    ) -> Result<(), CloseFrame> {
        self.violations
            .admit(now, VIOLATION_WINDOW, VIOLATIONS_TO_CLOSE);
        let dropped = self.violations.0.len();
        if dropped == VIOLATIONS_TO_CLOSE {
            warn!(
                id,
                limit,
                allowed = allowed.get(),
                dropped,
                "closing player connection over rate limit"
            );
            return Err(CloseFrame {
                code: close_code::POLICY,
                reason: "message rate limit exceeded".into(),
            });
        }
        if dropped == 1 {
            warn!(
                id,
                limit,
                allowed = allowed.get(),
                "dropping excessive client messages"
            );
        }
        Ok(())
    }
}

/// Axum rejects oversized frames and assembled messages before the gateway sees their data.
pub(crate) fn oversized_close(id: EntityId, err: &axum::Error) -> Option<CloseFrame> {
    let tungstenite::Error::Capacity(CapacityError::MessageTooLong { size, max_size }) =
        err.source()?.downcast_ref::<tungstenite::Error>()?
    else {
        return None;
    };
    warn!(
        id,
        size, max_size, "closing player connection over WebSocket size limit"
    );
    Some(CloseFrame {
        code: close_code::SIZE,
        reason: "message too large".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tungstenite::protocol::frame::{
        coding::{Data, OpCode},
        Frame,
    };

    fn input(tick: u64) -> Message {
        Message::text(serde_json::json!({ "t": "input", "tick": tick, "input": 1 }).to_string())
    }

    fn command() -> Message {
        Message::text(r#"{"t":"command","name":"set_points","command":1}"#)
    }

    #[test]
    fn an_input_burst_is_limited_by_the_receiving_tick() {
        let mut traffic = Traffic::new(GatewayLimits {
            max_inputs_per_tick: NonZeroU32::new(2).unwrap(),
            ..GatewayLimits::DEFAULT
        });
        let now = Instant::now();
        for client_tick in [32, 33] {
            let admitted = traffic.receive(7, input(client_tick), 32, now).unwrap();
            assert!(matches!(admitted, Some(ClientMsg::Input { tick, .. }) if tick == client_tick));
        }
        assert!(traffic.receive(7, input(34), 32, now).unwrap().is_none());
        assert!(traffic.receive(7, input(35), 33, now).unwrap().is_some());
    }

    #[test]
    fn command_capacity_refills_across_a_rolling_second() {
        let mut traffic = Traffic::new(GatewayLimits {
            max_commands_per_second: NonZeroU32::new(2).unwrap(),
            ..GatewayLimits::DEFAULT
        });
        let now = Instant::now();
        let later = now + Duration::from_millis(900);
        assert!(traffic.receive(7, command(), 32, now).unwrap().is_some());
        assert!(traffic.receive(7, command(), 41, later).unwrap().is_some());
        assert!(traffic.receive(7, command(), 41, later).unwrap().is_none());
        assert!(traffic.receive(7, input(41), 41, later).unwrap().is_some());
        assert!(traffic
            .receive(7, command(), 42, now + SECOND)
            .unwrap()
            .is_some());
        assert!(traffic
            .receive(7, command(), 42, now + SECOND)
            .unwrap()
            .is_none());
    }

    #[test]
    fn control_and_malformed_messages_count_toward_the_total_budget() {
        let mut traffic = Traffic::new(GatewayLimits {
            max_messages_per_second: NonZeroU32::new(3).unwrap(),
            ..GatewayLimits::DEFAULT
        });
        let now = Instant::now();
        let ping = Message::Ping(bytes::Bytes::new());
        let malformed = Message::text("{");
        let settings = Message::text(r#"{"t":"settings"}"#);
        assert!(traffic.receive(7, ping, 32, now).unwrap().is_none());
        assert!(traffic.receive(7, malformed, 32, now).unwrap().is_none());
        assert!(traffic.receive(7, settings, 32, now).unwrap().is_some());
        assert!(traffic.receive(7, command(), 32, now).unwrap().is_none());
        assert!(traffic
            .receive(7, command(), 42, now + SECOND)
            .unwrap()
            .is_some());
    }

    #[test]
    fn quiet_connections_forgive_old_drops_and_repeated_drops_close_the_socket() {
        let limits = GatewayLimits {
            max_commands_per_second: NonZeroU32::MIN,
            ..GatewayLimits::DEFAULT
        };
        let mut traffic = Traffic::new(limits);
        let now = Instant::now();
        for at in [now, now + VIOLATION_WINDOW] {
            assert!(traffic.receive(7, command(), 32, at).unwrap().is_some());
            for _ in 0..VIOLATIONS_TO_CLOSE - 1 {
                assert!(traffic.receive(7, command(), 32, at).unwrap().is_none());
            }
        }
        let at = now + VIOLATION_WINDOW;
        assert_eq!(
            traffic.receive(7, command(), 32, at).unwrap_err().code,
            close_code::POLICY
        );
        let mut replacement = Traffic::new(limits);
        assert!(replacement.receive(7, command(), 32, at).unwrap().is_some());
    }

    #[test]
    fn only_an_oversized_receive_error_maps_to_the_size_close_code() {
        let too_large = axum::Error::new(tungstenite::Error::Capacity(
            CapacityError::MessageTooLong {
                size: 4097,
                max_size: 4096,
            },
        ));
        assert_eq!(
            oversized_close(7, &too_large).unwrap().code,
            close_code::SIZE
        );
        let closed = axum::Error::new(tungstenite::Error::ConnectionClosed);
        assert!(oversized_close(7, &closed).is_none());
    }

    #[tokio::test]
    async fn the_websocket_limit_counts_the_whole_fragmented_message() {
        let limits = GatewayLimits {
            max_message_bytes: NonZeroUsize::new(16).unwrap(),
            ..GatewayLimits::DEFAULT
        };
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move |upgrade: WebSocketUpgrade| async move {
                limits.apply(upgrade).on_upgrade(|mut socket| async move {
                    let within_limit = socket.recv().await.unwrap().unwrap();
                    socket.send(within_limit).await.unwrap();
                    let err = socket.recv().await.unwrap().unwrap_err();
                    socket
                        .send(Message::Close(oversized_close(7, &err)))
                        .await
                        .unwrap();
                })
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let result = tokio::task::spawn_blocking(move || {
            let stream = std::net::TcpStream::connect(address).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let (mut socket, _) = tungstenite::client(format!("ws://{address}/"), stream).unwrap();
            let fragmented = |tail: usize| {
                [
                    Frame::message(vec![b'a'; 8], OpCode::Data(Data::Text), false),
                    Frame::message(vec![b'b'; tail], OpCode::Data(Data::Continue), true),
                ]
            };
            for frame in fragmented(8) {
                socket.send(tungstenite::Message::Frame(frame)).unwrap();
            }
            assert_eq!(
                socket.read().unwrap(),
                tungstenite::Message::text("aaaaaaaabbbbbbbb")
            );
            for frame in fragmented(9) {
                socket.send(tungstenite::Message::Frame(frame)).unwrap();
            }
            let tungstenite::Message::Close(Some(close)) = socket.read().unwrap() else {
                panic!("expected a close frame with a status code");
            };
            assert_eq!(u16::from(close.code), close_code::SIZE);
        })
        .await;
        server.abort();
        result.unwrap();
    }
}
