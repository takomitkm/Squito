use anyhow::{bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{Device, DeviceDescription, DeviceId, DeviceType};

#[derive(Debug, Clone)]
pub struct OutputDeviceInfo {
    pub name: String,
    pub kind: String,
    pub is_default: bool,
    pub is_headphone: bool,
}

/// Form-factor metadata takes precedence. Only an Unknown form factor falls back
/// to name matching; an explicit Speaker classification is never overridden.
pub fn is_headphone_description(description: &DeviceDescription) -> bool {
    classify_device(description.device_type(), description.name())
}

/// Classify using structured endpoint metadata first. Device names are only a
/// fallback when the platform reports an unknown form factor.
pub fn classify_device(device_type: DeviceType, name: &str) -> bool {
    match device_type {
        DeviceType::Headphones | DeviceType::Headset => true,
        DeviceType::Unknown => name_looks_like_headphones(name),
        _ => false,
    }
}

pub fn name_looks_like_headphones(name: &str) -> bool {
    let normalized = name.to_lowercase();
    [
        "headphones",
        "headphone",
        "headset",
        "earphones",
        "earphone",
        "earbuds",
        "earbud",
        "耳机",
        "耳麦",
        "入耳",
        "头戴",
    ]
    .iter()
    .any(|needle| normalized.contains(needle))
}

/// The stable endpoint id of `device`, or `None` once the endpoint is gone.
fn endpoint_id(device: &Device) -> Option<DeviceId> {
    device.id().ok()
}

/// The endpoint id of the current default output, if there is one.
///
/// The default-output handle returned by CPAL names a *role*, not an endpoint, so it
/// never compares equal to an enumerated endpoint. The default is therefore identified
/// by its endpoint id, which is the same for both handles.
fn default_output_id(host: &cpal::Host) -> Option<DeviceId> {
    host.default_output_device()
        .and_then(|device| endpoint_id(&device))
}

/// A display name for an endpoint whose description could not be read.
///
/// `Display for Device` formats through `description()` again and panics if that fails
/// too, so the endpoint id is used instead; it does not need the property store.
fn unidentified_name(device: &Device) -> String {
    endpoint_id(device).map_or_else(
        || String::from("unidentified endpoint"),
        |id| id.to_string(),
    )
}

pub fn list_output_devices() -> Result<Vec<OutputDeviceInfo>> {
    let host = cpal::default_host();
    let default_id = default_output_id(&host);
    let devices = host
        .output_devices()
        .context("could not enumerate output devices")?;
    let mut result = Vec::new();

    for device in devices {
        let is_default = default_id
            .as_ref()
            .is_some_and(|id| endpoint_id(&device).is_some_and(|candidate| candidate == *id));
        match device.description() {
            Ok(description) => result.push(OutputDeviceInfo {
                name: description.name().to_owned(),
                kind: description.device_type().to_string(),
                is_default,
                is_headphone: is_headphone_description(&description),
            }),
            // Without a description the endpoint is unidentified. It is listed, but it
            // is never guessed to be a headphone.
            Err(error) => result.push(OutputDeviceInfo {
                name: unidentified_name(&device),
                kind: format!("Unknown ({error})"),
                is_default,
                is_headphone: false,
            }),
        }
    }
    Ok(result)
}

/// A snapshot of the current default output endpoint used by the scheduler's
/// polling loop. This never fails: when no endpoint is available, or the endpoint
/// cannot be described, it reports an unrecognized endpoint so the scheduler waits.
#[derive(Debug, Clone)]
pub struct CurrentEndpoint {
    name: String,
    kind: String,
    is_headphone: bool,
}

impl CurrentEndpoint {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn kind(&self) -> &str {
        &self.kind
    }

    pub fn is_headphone(&self) -> bool {
        self.is_headphone
    }
}

/// Query the current default output endpoint without requiring it to be
/// recognized. The scheduler polls this every cycle.
pub fn current_default_endpoint() -> CurrentEndpoint {
    let host = cpal::default_host();
    let device = match host.default_output_device() {
        Some(device) => device,
        None => {
            return CurrentEndpoint {
                name: String::new(),
                kind: String::from("None"),
                is_headphone: false,
            }
        }
    };

    match device.description() {
        Ok(description) => CurrentEndpoint {
            name: description.name().to_owned(),
            kind: description.device_type().to_string(),
            is_headphone: is_headphone_description(&description),
        },
        // No description means no form factor, so there is nothing to classify. The
        // name fallback applies only to a successful description of an unknown type.
        Err(error) => CurrentEndpoint {
            name: unidentified_name(&device),
            kind: format!("Unknown ({error})"),
            is_headphone: false,
        },
    }
}

/// Resolve the default output endpoint and require it to be recognized as
/// headphones/headset. Returns the endpoint's name and form factor.
///
/// The device returned is the concrete endpoint that holds the default role, looked up
/// by its endpoint id. A stream built on CPAL's default-output handle follows the role
/// when the system default changes, which could move audio to an endpoint that was
/// never classified (for example speakers). The concrete endpoint does not follow it.
pub fn recognized_default_headphone() -> Result<(Device, String, String)> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .context("no default audio output device is available")?;
    let description = device.description().context(
        "could not read the default output description, so it cannot be identified as headphones/headset; refusing to play",
    )?;
    let name = description.name().to_owned();
    let kind = description.device_type().to_string();

    if !is_headphone_description(&description) {
        bail!(
            "default output is not positively identified as headphones/headset (name: \"{name}\", type: {kind}); refusing to play"
        );
    }

    let id = endpoint_id(&device)
        .context("the default output endpoint has no endpoint id any more; refusing to play")?;
    let endpoint = host.device_by_id(&id).context(
        "the default output endpoint disappeared before it could be opened; refusing to play",
    )?;
    Ok((endpoint, name, kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_headphone_types_are_accepted() {
        assert!(classify_device(DeviceType::Headphones, "Audio endpoint"));
        assert!(classify_device(DeviceType::Headset, "Audio endpoint"));
    }

    #[test]
    fn explicit_non_headphone_types_are_not_overridden_by_name() {
        assert!(!classify_device(
            DeviceType::Speaker,
            "Headphones (misreported name)"
        ));
        assert!(!classify_device(DeviceType::Handset, "USB Headset"));
    }

    #[test]
    fn unknown_type_uses_name_as_best_effort_fallback() {
        assert!(classify_device(DeviceType::Unknown, "USB Headset"));
        assert!(!classify_device(DeviceType::Unknown, "USB Audio Device"));
    }

    #[test]
    fn name_fallback_recognizes_common_headphone_names() {
        for name in [
            "Headphones (Realtek Audio)",
            "USB Headset",
            "Bluetooth Earbuds",
            "蓝牙耳机",
            "USB 耳麦",
            "入耳式监听",
        ] {
            assert!(name_looks_like_headphones(name), "{name}");
        }
    }

    #[test]
    fn name_fallback_does_not_guess_generic_audio_devices() {
        for name in [
            "Speakers (Realtek Audio)",
            "USB Audio Device",
            "Digital Output",
        ] {
            assert!(!name_looks_like_headphones(name), "{name}");
        }
    }

    #[test]
    fn name_fallback_is_not_fooled_by_endpoint_ids_or_placeholders() {
        // An endpoint that cannot be described is reported by its endpoint id or by a
        // placeholder. Neither may be mistaken for a headphone name.
        for name in [
            "wasapi:{0.0.0.00000000}.{6f1a2b3c-0000-0000-0000-000000000000}",
            "unidentified endpoint",
            "",
        ] {
            assert!(!name_looks_like_headphones(name), "{name}");
        }
    }
}
