//! Finding the devices that play sound.
//!
//! A device is remembered by the id its driver gives it, which stays the same
//! when it is unplugged and comes back. Its name is only for people.

use cpal::traits::DeviceTrait as _;
use cpal::traits::HostTrait as _;
use siphon_shared::settings::SoundOutput;

/// The system's sound driver.
#[cfg(not(target_os = "linux"))]
fn host() -> cpal::Host {
    cpal::default_host()
}

/// The sound server, or ALSA when there is none.
///
/// This is a new connection each time, because two streams cannot share one.
/// The server refuses one now and then, when it reads the greeting before the
/// kernel has told it who sent that. cpal would go on to ALSA.
#[cfg(target_os = "linux")]
fn host() -> cpal::Host {
    for _ in 0..4 {
        match cpal::host_from_id(cpal::HostId::PulseAudio) {
            Ok(server) => return server,
            Err(failure) if failure.kind() == cpal::ErrorKind::PermissionDenied => {}
            Err(_) => break,
        }
    }
    cpal::default_host()
}

/// The devices there are now. Asks every driver, so not on the UI thread.
pub fn list() -> Vec<SoundOutput> {
    let devices = match host().output_devices() {
        Ok(devices) => devices,
        Err(failure) => {
            tracing::warn!(target: "media", "list the sound outputs: {failure}");
            return Vec::new();
        }
    };
    let mut outputs: Vec<SoundOutput> = devices
        .filter_map(|device| {
            Some(SoundOutput {
                id: device.id().ok()?.to_string(),
                name: device.description().ok()?.name().to_owned(),
            })
        })
        .collect();
    outputs.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
    outputs.dedup_by(|a, b| a.id == b.id);
    outputs
}

/// A device that was picked, unless it is not connected.
pub fn find(output: &SoundOutput) -> Option<cpal::Device> {
    host().device_by_id(&output.id.parse().ok()?)
}

/// The device the system plays sound on.
pub fn system_default() -> Option<cpal::Device> {
    host().default_output_device()
}
