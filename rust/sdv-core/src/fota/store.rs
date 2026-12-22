//! Memory-backed A/B image slots and boot control of a simulated ECU.
//!
//! Lives as long as the `Sim`: a reset of the simulator is a new car with factory software.

use super::image::LogicalImage;
use sdv_fota::{
    BootControl, BootDecision, BootState, ImageStorage, LastTrialResult, Slot, TrialImage,
    TrialOutcome, VersionString,
};

pub const FACTORY_VERSION: &str = "1.0.0";
const FACTORY_SECURITY_VERSION: u64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// A write outside the announced size or order, or a slot that is not being written.
    BadWrite,
    NoTrialPending,
}

pub struct MemImages {
    slots: [Vec<u8>; 2],
    writing: Option<(Slot, usize, Vec<u8>)>,
}

impl MemImages {
    pub fn factory() -> Self {
        Self {
            slots: [LogicalImage::default().to_payload(), Vec::new()],
            writing: None,
        }
    }

    pub fn image(&self, slot: Slot) -> &[u8] {
        &self.slots[slot as usize]
    }
}

impl ImageStorage for MemImages {
    type Error = StoreError;

    fn begin_inactive_image(&mut self, active: Slot, image_size: u32) -> Result<Slot, StoreError> {
        let slot = active.other();
        self.writing = Some((slot, image_size as usize, Vec::new()));
        Ok(slot)
    }

    fn write_image_chunk(
        &mut self,
        slot: Slot,
        offset: u32,
        chunk: &[u8],
    ) -> Result<(), StoreError> {
        match &mut self.writing {
            Some((s, size, data))
                if *s == slot
                    && data.len() == offset as usize
                    && data.len() + chunk.len() <= *size =>
            {
                data.extend_from_slice(chunk);
                Ok(())
            }
            _ => Err(StoreError::BadWrite),
        }
    }

    fn finish_inactive_image(&mut self, slot: Slot) -> Result<(), StoreError> {
        match self.writing.take() {
            Some((s, size, data)) if s == slot && data.len() == size => {
                self.slots[slot as usize] = data;
                Ok(())
            }
            _ => Err(StoreError::BadWrite),
        }
    }

    fn abort_inactive_image(&mut self, _slot: Slot) {
        self.writing = None;
    }

    fn read_image_chunk(
        &self,
        slot: Slot,
        offset: u32,
        buffer: &mut [u8],
    ) -> Result<usize, StoreError> {
        let rest = self.image(slot).get(offset as usize..).unwrap_or(&[]);
        let n = rest.len().min(buffer.len());
        buffer[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }
}

/// Same rules as the Linux backend of `sdv-fota`: every boot of a trial costs one attempt, and with
/// none left the next boot selects the previous image.
pub struct MemBoot {
    state: BootState,
}

impl MemBoot {
    pub fn factory() -> Self {
        Self {
            state: BootState {
                active: Slot::A,
                active_version: VersionString::try_from_str(FACTORY_VERSION)
                    .expect("the factory version fits"),
                highest_security_version: FACTORY_SECURITY_VERSION,
                trial: None,
                last_trial: None,
            },
        }
    }

    pub fn boot_state(&self) -> &BootState {
        &self.state
    }

    fn end_trial(&mut self, outcome: TrialOutcome) -> Result<TrialImage, StoreError> {
        let trial = self.state.trial.take().ok_or(StoreError::NoTrialPending)?;
        self.state.last_trial = Some(LastTrialResult::from_trial(trial, outcome));
        Ok(trial)
    }
}

impl BootControl for MemBoot {
    type Error = StoreError;

    fn state(&self) -> Result<BootState, StoreError> {
        Ok(self.state)
    }

    fn schedule_trial(&mut self, trial: TrialImage) -> Result<(), StoreError> {
        self.state.trial = Some(trial);
        Ok(())
    }

    fn select_for_boot(&mut self) -> Result<BootDecision, StoreError> {
        match &mut self.state.trial {
            Some(trial) if trial.boots_left > 0 => {
                trial.boots_left -= 1;
                return Ok(BootDecision {
                    slot: trial.slot,
                    trial: true,
                });
            }
            Some(_) => {
                self.end_trial(TrialOutcome::RolledBack)?;
            }
            None => {}
        }
        Ok(BootDecision {
            slot: self.state.active,
            trial: false,
        })
    }

    fn commit_trial(&mut self) -> Result<(), StoreError> {
        let trial = self.end_trial(TrialOutcome::Committed)?;
        self.state.active = trial.slot;
        self.state.active_version = trial.version;
        self.state.highest_security_version = self
            .state
            .highest_security_version
            .max(trial.security_version);
        Ok(())
    }

    fn rollback_trial(&mut self) -> Result<(), StoreError> {
        self.end_trial(TrialOutcome::RolledBack).map(|_| ())
    }
}
