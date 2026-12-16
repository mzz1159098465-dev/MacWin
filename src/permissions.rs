use anyhow::{Result, ensure};
use core_foundation::{
    base::TCFType,
    boolean::CFBoolean,
    dictionary::{CFDictionary, CFDictionaryRef},
    string::{CFString, CFStringRef},
};
use std::process::Command;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
    static kAXTrustedCheckOptionPrompt: CFStringRef;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightListenEventAccess() -> bool;
    fn CGRequestListenEventAccess() -> bool;
    fn CGPreflightPostEventAccess() -> bool;
    fn CGRequestPostEventAccess() -> bool;
}

#[derive(Clone, Copy)]
pub struct Missing {
    pub input_monitoring: bool,
    pub accessibility: bool,
}

impl Missing {
    pub fn any(self) -> bool {
        self.input_monitoring || self.accessibility
    }
}

pub fn accessibility_allowed() -> bool {
    unsafe { AXIsProcessTrusted() }
}

pub fn missing(controller: bool) -> Missing {
    Missing {
        input_monitoring: controller && !unsafe { CGPreflightListenEventAccess() },
        accessibility: !accessibility_allowed()
            || (controller && !unsafe { CGPreflightPostEventAccess() }),
    }
}

/// Call only in response to a foreground user action, never during auto-reconnect.
pub fn request(controller: bool) {
    if controller && !unsafe { CGPreflightListenEventAccess() } {
        unsafe { CGRequestListenEventAccess() };
    }
    if !accessibility_allowed() {
        let key = unsafe { CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt) };
        let options = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::true_value())]);
        unsafe { AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) };
    } else if controller && !unsafe { CGPreflightPostEventAccess() } {
        unsafe { CGRequestPostEventAccess() };
    }
}

pub enum Settings {
    InputMonitoring,
    Accessibility,
}

impl Settings {
    pub fn open(self) -> Result<()> {
        let anchor = match self {
            Self::InputMonitoring => "Privacy_ListenEvent",
            Self::Accessibility => "Privacy_Accessibility",
        };
        for pane in [
            "com.apple.preference.security",
            "com.apple.settings.PrivacySecurity.extension",
        ] {
            let url = format!("x-apple.systempreferences:{pane}?{anchor}");
            if Command::new("/usr/bin/open").arg(url).status()?.success() {
                return Ok(());
            }
        }
        ensure!(
            Command::new("/usr/bin/open")
                .arg("x-apple.systempreferences:com.apple.preference.security")
                .status()?
                .success(),
            "无法打开系统设置"
        );
        Ok(())
    }
}
