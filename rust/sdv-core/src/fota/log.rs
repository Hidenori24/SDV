//! Log of the updates (ADR-0005), one JSON object per line. Kept apart from the simulation log, whose
//! columns and reference files stay as they are.

use sdv_fota::Ecu;
use serde::Serialize;

/// Older entries are dropped beyond this.
pub const MAX_ENTRIES: usize = 256;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Entry {
    /// Simulated time [s].
    pub t: f32,
    pub ecu: &'static str,
    /// `requested`, `refused` (by the VCU), then what the ECU reports: `receiving`, `staged`,
    /// `trial_started`, `committed`, `rolled_back`, `rejected`, `aborted`.
    pub event: &'static str,
    /// Active version before the update.
    pub from_version: String,
    /// Version of the package once the ECU has verified it.
    pub to_version: Option<String>,
    /// Error code of ADR-0005, empty when nothing went wrong.
    pub detail: &'static str,
}

#[derive(Default)]
pub struct UpdateLog {
    entries: Vec<Entry>,
}

impl UpdateLog {
    pub fn push(&mut self, entry: Entry) {
        if self.entries.len() == MAX_ENTRIES {
            self.entries.remove(0);
        }
        self.entries.push(entry);
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn to_jsonl(&self) -> String {
        self.entries
            .iter()
            .map(|e| serde_json::to_string(e).expect("entries are always serializable") + "\n")
            .collect()
    }
}

pub fn ecu_name(ecu: Ecu) -> &'static str {
    match ecu {
        Ecu::Engine => "engine",
        Ecu::Brake => "brake",
        Ecu::Steering => "steering",
        Ecu::Vehicle => "vehicle",
    }
}
