//! Update channel (ADR-0005, decision 6): carries the package data beside the control bus, so that
//! a transfer cannot delay the 10 / 20 ms frames. On a real car this is the diagnostic link (UDS
//! over CAN FD, DoIP); here it has its own delay, loss and break like the vehicle bus.

use super::ecu::{BlockAck, UpdateBlock};
use crate::bus::LinkFaults;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChannelMessage {
    /// VCU -> ECU
    Block(UpdateBlock),
    /// ECU -> VCU
    Ack(BlockAck),
}

#[derive(Default)]
pub struct UpdateChannel {
    pub faults: LinkFaults,
    in_flight: Vec<(u64, ChannelMessage)>,
}

impl UpdateChannel {
    pub fn send(&mut self, now_tick: u64, message: ChannelMessage) {
        if self.faults.passes() {
            self.in_flight
                .push((now_tick + self.faults.delay_ticks, message));
        }
    }

    /// Remove and return what is due, in send order.
    pub fn deliver(&mut self, now_tick: u64) -> Vec<ChannelMessage> {
        let (due, later) = std::mem::take(&mut self.in_flight)
            .into_iter()
            .partition(|(due_tick, _)| *due_tick <= now_tick);
        self.in_flight = later;
        due.into_iter().map(|(_, message)| message).collect()
    }
}
