use anyhow::{bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{Device, DeviceDescription, DeviceType};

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

pub fn list_output_devices() -> Result<Vec<OutputDeviceInfo>> {
    let host = cpal::default_host();
    let default = host.default_output_device();
    let devices = host
        .output_devices()
        .context("could not enumerate output devices")?;
    let mut result = Vec::new();

    for device in devices {
        let is_default = default.as_ref().is_some_and(|value| value == &device);
        match device.description() {
            Ok(description) => result.push(OutputDeviceInfo {
                name: description.name().to_owned(),
                kind: description.device_type().to_string(),
                is_default,
                is_headphone: is_headphone_description(&description),
            }),
            Err(error) => result.push(OutputDeviceInfo {
                name: device.to_string(),
                kind: format!("Unknown ({error})"),
                is_default,
                is_headphone: name_looks_like_headphones(&device.to_string()),
            }),
        }
    }
    Ok(result)
}

/// A snapshot of the current default output endpoint used by the scheduler's
/// polling loop. This never fails: when no endpoint is available it reports an
/// empty name and `is_headphone == false`, so the scheduler simply waits.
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

    let (name, kind, recognized) = match device.description() {
        Ok(description) => (
            description.name().to_owned(),
            description.device_type().to_string(),
            is_headphone_description(&description),
        ),
        Err(error) => {
            let name = device.to_string();
            let recognized = name_looks_like_headphones(&name);
            (name, format!("Unknown ({error})"), recognized)
        }
    };

    CurrentEndpoint {
        name,
        kind,
        is_headphone: recognized,
    }
}

pub fn recognized_default_headphone() -> Result<(Device, String, String)> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .context("no default audio output device is available")?;

    let (name, kind, recognized) = match device.description() {
        Ok(description) => (
            description.name().to_owned(),
            description.device_type().to_string(),
            is_headphone_description(&description),
        ),
        Err(error) => {
            let name = device.to_string();
            let recognized = name_looks_like_headphones(&name);
            (name, format!("Unknown ({error})"), recognized)
        }
    };

    if !recognized {
        bail!(
            "default output is not positively identified as headphones/headset (name: \"{name}\", type: {kind}); refusing to play"
        );
    }

    Ok((device, name, kind))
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
}
