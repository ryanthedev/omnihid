//! Reading `OmniMicProducerUID` from the driver bundle's `Info.plist`.
use objc2_core_foundation::{CFBundle, CFNumber, CFString, CFType};
use omnimic_ring::DRIVER_BUNDLE_ID;

const PRODUCER_UID_KEY: &str = "OmniMicProducerUID";

/// Read `OmniMicProducerUID` (`u32`) from the driver bundle's `Info.plist` via
/// `CFBundleGetBundleWithIdentifier("com.omnihid.omnimic.driver")`.
///
/// Falls back to `geteuid()` ONLY in headless unit tests (`#[cfg(test)]`).
/// In production builds, returns `None` (fail closed) if the bundle or key is missing or invalid.
pub fn read_producer_uid(override_uid: Option<u32>) -> Option<u32> {
    if let Some(uid) = override_uid {
        return Some(uid);
    }

    let bundle_id = CFString::from_str(DRIVER_BUNDLE_ID);
    if let Some(bundle) = CFBundle::bundle_with_identifier(Some(&bundle_id)) {
        let key = CFString::from_str(PRODUCER_UID_KEY);
        let value = bundle.value_for_info_dictionary_key(Some(&key))?;
        return parse_uid(&value);
    }

    #[cfg(test)]
    {
        // SAFETY: `geteuid` has no preconditions.
        Some(unsafe { libc::geteuid() })
    }

    #[cfg(not(test))]
    {
        None
    }
}

fn parse_uid(value: &CFType) -> Option<u32> {
    if let Some(num) = value.downcast_ref::<CFNumber>() {
        let v = num.as_i64()?;
        return u32::try_from(v).ok();
    }
    if let Some(s) = value.downcast_ref::<CFString>() {
        return s.to_string().trim().parse::<u32>().ok();
    }
    None
}
