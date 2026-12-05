use std::fmt;
use std::io::{self, Write};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::EventLog::{
    DeregisterEventSource, EVENTLOG_ERROR_TYPE, EVENTLOG_INFORMATION_TYPE, RegisterEventSourceW,
    ReportEventW,
};
use windows::core::PCWSTR;

use crate::windows_service::SERVICE_NAME;

pub(crate) enum Event {
    Ready = 1000,
    Stopped = 1001,
    Error = 1002,
    Panic = 1003,
    Info = 1004,
}

macro_rules! service_log {
    ($event:ident, $($arg:tt)*) => {
        $crate::windows_event_log::log(
            $crate::windows_event_log::Event::$event,
            format_args!($($arg)*),
        )
    };
}
pub(crate) use service_log;

pub(crate) fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        service_log!(Panic, "{info}");
        previous(info);
    }));
}

pub(crate) fn log(event: Event, message: fmt::Arguments<'_>) {
    let message = fmt::format(message);
    if let Err(error) = write_event(event, &message) {
        // Logging failure must not cause a second panic or change service status.
        let _ = writeln!(io::stderr().lock(), "{message} (Application log: {error})");
    }
}

fn write_event(event: Event, message: &str) -> windows::core::Result<()> {
    let source = Source(unsafe { RegisterEventSourceW(PCWSTR::null(), SERVICE_NAME) }?);
    let level = match event {
        Event::Ready | Event::Stopped | Event::Info => EVENTLOG_INFORMATION_TYPE,
        Event::Error | Event::Panic => EVENTLOG_ERROR_TYPE,
    };
    let text = event_text(message);
    unsafe {
        ReportEventW(
            source.0,
            level,
            0,
            event as u32,
            None,
            0,
            Some(&[PCWSTR(text.as_ptr())]),
            None,
        )
    }
}

fn event_text(message: &str) -> Vec<u16> {
    // Keep the insertion well below the API limit, without splitting a surrogate pair.
    const MAX_UNITS: usize = 4096;
    let mut text = Vec::new();
    for ch in message.chars() {
        if text.len() + ch.len_utf16() > MAX_UNITS {
            break;
        }
        let ch = if ch == '\0' { '\u{fffd}' } else { ch };
        text.extend_from_slice(ch.encode_utf16(&mut [0; 2]));
    }
    text.push(0);
    text
}

struct Source(HANDLE);

impl Drop for Source {
    fn drop(&mut self) {
        let _ = unsafe { DeregisterEventSource(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_and_terminates_event_text() {
        let prefix = format!("x\0{}", "a".repeat(4093));
        let text = event_text(&format!("{prefix}🦀"));
        let (terminator, content) = text.split_last().unwrap();
        assert_eq!(*terminator, 0);
        assert_eq!(
            String::from_utf16(content).unwrap(),
            prefix.replace('\0', "\u{fffd}")
        );
    }

    #[test]
    #[ignore = "writes a diagnostic event to the local Application log"]
    fn writes_event_to_application_log() -> windows::core::Result<()> {
        write_event(Event::Ready, "qbt Application log smoke test")
    }

    #[test]
    #[ignore = "installs the process-wide hook; run this test by itself"]
    fn logs_rust_panic_to_application_log() {
        install_panic_hook();
        assert!(std::panic::catch_unwind(|| panic!("qbt panic log smoke test")).is_err());
    }
}
