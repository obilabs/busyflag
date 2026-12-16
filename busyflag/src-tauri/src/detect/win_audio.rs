//! Windows microphone detection through the Core Audio session API.
//!
//! Recent Windows 11 builds stopped keeping the CapabilityAccessManager
//! consent store current for some apps (Teams, browsers), so the registry
//! alone misses calls. Every capture stream, whatever the app, shows up as an
//! audio session on a capture endpoint, and a session in
//! `AudioSessionStateActive` is one that is recording right now. Reading
//! session state needs no microphone permission and opens no stream.
//!
//! The COM part sits behind [`CaptureSessions`] so the merge and exclusion
//! rules in [`mic_users`] can be tested with a fake.

use crate::config::Config;

/// One active capture session: which process, on which input device.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CaptureSession {
    pub pid: u32,
    /// Full path of the process image, empty if it could not be read.
    pub exe: String,
    /// Friendly name of the capture endpoint, empty if it could not be read.
    pub device: String,
    /// The shared system-sounds session (never a real recording).
    pub system_sounds: bool,
}

/// What Core Audio reported in one poll.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Snapshot {
    /// Active capture endpoints (input devices) seen.
    pub devices: usize,
    /// Active sessions on those endpoints.
    pub sessions: Vec<CaptureSession>,
}

/// Source of active capture sessions. The real one talks to Core Audio.
pub(crate) trait CaptureSessions: Send {
    fn active(&mut self) -> Result<Snapshot, String>;
}

/// Which signal saw an app using the microphone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Via {
    Registry,
    AudioSession,
    Both,
}

impl Via {
    pub fn label(self) -> &'static str {
        match self {
            Via::Registry => "registry",
            Via::AudioSession => "audio session",
            Via::Both => "audio session + registry",
        }
    }
}

/// Mic users from both signals: the registry names first, then any app with
/// an active capture session that is not excluded. Busy when either has one.
/// An app seen by both is listed once, marked [`Via::Both`].
///
/// Excluded: Busyflag itself (`own_pid`), pid 0 and the system-sounds session,
/// apps in `ignore_apps` (matched on the display name and the exe file name)
/// and devices in `ignore_devices`.
pub(crate) fn mic_users(
    registry: Vec<String>,
    sessions: &[CaptureSession],
    own_pid: u32,
    cfg: &Config,
    mut name_of: impl FnMut(&str) -> String,
) -> Vec<(String, Via)> {
    let mut out: Vec<(String, Via)> = vec![];
    for name in registry {
        if !out.iter().any(|(n, _)| *n == name) {
            out.push((name, Via::Registry));
        }
    }
    for s in sessions {
        if s.pid == 0 || s.pid == own_pid || s.system_sounds {
            continue;
        }
        if !s.device.is_empty() && cfg.ignores_device(&s.device) {
            continue;
        }
        let file = s.exe.rsplit(['\\', '/']).next().unwrap_or_default();
        if !file.is_empty() && cfg.ignores_app(file) {
            continue;
        }
        let name = if s.exe.is_empty() {
            format!("pid {}", s.pid)
        } else {
            name_of(&s.exe)
        };
        if cfg.ignores_app(&name) {
            continue;
        }
        match out.iter_mut().find(|(n, _)| *n == name) {
            Some((_, via)) if *via == Via::Registry => *via = Via::Both,
            Some(_) => {}
            None => out.push((name, Via::AudioSession)),
        }
    }
    out
}

/// For the app log: "Microsoft Teams (audio session), Zoom (registry)".
pub(crate) fn describe(users: &[(String, Via)]) -> String {
    if users.is_empty() {
        return "none".into();
    }
    users
        .iter()
        .map(|(n, v)| format!("{n} ({})", v.label()))
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) use core_audio::CoreAudio;

mod core_audio {
    use super::{CaptureSession, CaptureSessions, Snapshot};
    use windows::core::{Interface, PWSTR};
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Foundation::{CloseHandle, RPC_E_CHANGED_MODE, S_OK};
    use windows::Win32::Media::Audio::{
        eCapture, AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2, IMMDevice,
        IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
        STGM_READ,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    /// COM for the calling thread, initialised once per thread and released
    /// when the thread ends. The detector lives on the poll thread, so in
    /// practice that is the only thread that ever gets here.
    struct Apartment {
        usable: bool,
        owned: bool,
    }

    impl Apartment {
        fn init() -> Self {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr.is_ok() {
                // S_OK or S_FALSE: either way this call must be balanced.
                Self {
                    usable: true,
                    owned: true,
                }
            } else if hr == RPC_E_CHANGED_MODE {
                // Someone already made this thread single-threaded; COM is
                // still usable from it, and it is not ours to uninitialise.
                Self {
                    usable: true,
                    owned: false,
                }
            } else {
                log::warn!("audio sessions: CoInitializeEx failed: {hr:?}");
                Self {
                    usable: false,
                    owned: false,
                }
            }
        }
    }

    impl Drop for Apartment {
        fn drop(&mut self) {
            if self.owned {
                unsafe { CoUninitialize() };
            }
        }
    }

    thread_local! {
        static APARTMENT: Apartment = Apartment::init();
    }

    /// The real source. Holds no COM objects (they are not `Send`); each call
    /// takes a fresh snapshot, which also avoids the session enumerator going
    /// stale.
    pub(crate) struct CoreAudio;

    impl CaptureSessions for CoreAudio {
        fn active(&mut self) -> Result<Snapshot, String> {
            if !APARTMENT.with(|a| a.usable) {
                return Err("COM is not available on this thread".into());
            }
            snapshot().map_err(|e| format!("{e}"))
        }
    }

    fn snapshot() -> windows::core::Result<Snapshot> {
        let mut out = Snapshot::default();
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let devices = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
            out.devices = devices.GetCount()? as usize;
            for i in 0..devices.GetCount()? {
                let Ok(device) = devices.Item(i) else {
                    continue;
                };
                // One bad endpoint (driver error, unplugged mid-call) must not
                // hide sessions on the others.
                match device_sessions(&device) {
                    Ok(mut s) => out.sessions.append(&mut s),
                    Err(e) => log::debug!("audio sessions: skipping a capture device: {e}"),
                }
            }
        }
        Ok(out)
    }

    unsafe fn device_sessions(device: &IMMDevice) -> windows::core::Result<Vec<CaptureSession>> {
        let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
        let sessions = manager.GetSessionEnumerator()?;
        let mut name: Option<String> = None;
        let mut out = vec![];
        for i in 0..sessions.GetCount()? {
            let Ok(control) = sessions.GetSession(i) else {
                continue;
            };
            if control.GetState().ok() != Some(AudioSessionStateActive) {
                continue;
            }
            let Ok(control) = control.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let pid = control.GetProcessId().unwrap_or(0);
            let device_name = name.get_or_insert_with(|| friendly_name(device)).clone();
            out.push(CaptureSession {
                pid,
                exe: process_path(pid),
                device: device_name,
                system_sounds: control.IsSystemSoundsSession() == S_OK,
            });
        }
        Ok(out)
    }

    unsafe fn friendly_name(device: &IMMDevice) -> String {
        device
            .OpenPropertyStore(STGM_READ)
            .and_then(|store| store.GetValue(&PKEY_Device_FriendlyName))
            .map(|v| v.to_string())
            .unwrap_or_default()
    }

    /// Full image path of a process, or empty (it exited, or it is protected).
    fn process_path(pid: u32) -> String {
        if pid == 0 {
            return String::new();
        }
        unsafe {
            let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                return String::new();
            };
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            );
            let _ = CloseHandle(handle);
            if ok.is_err() {
                return String::new();
            }
            String::from_utf16_lossy(&buf[..len as usize])
        }
    }

    #[cfg(test)]
    mod live {
        use super::*;

        /// Prints what Core Audio reports right now. Not part of the normal
        /// run: `cargo test live_capture_sessions -- --ignored --nocapture`.
        #[test]
        #[ignore]
        fn live_capture_sessions() {
            let snap = CoreAudio.active().expect("Core Audio query failed");
            println!("active capture devices: {}", snap.devices);
            println!("active capture sessions: {}", snap.sessions.len());
            for s in &snap.sessions {
                println!(
                    "  pid {} exe {:?} device {:?} system {}",
                    s.pid, s.exe, s.device, s.system_sounds
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(pid: u32, exe: &str) -> CaptureSession {
        CaptureSession {
            pid,
            exe: exe.into(),
            device: "Microphone (Realtek(R) Audio)".into(),
            system_sounds: false,
        }
    }

    /// Display name: the exe stem, like the fallback in the real namer.
    fn stem(path: &str) -> String {
        let file = path.rsplit('\\').next().unwrap_or(path);
        file.trim_end_matches(".exe").to_string()
    }

    fn no_ignores() -> Config {
        Config {
            ignore_apps: vec![],
            ignore_devices: vec![],
            ..Config::default()
        }
    }

    fn names(users: Vec<(String, Via)>) -> Vec<String> {
        users.into_iter().map(|(n, _)| n).collect()
    }

    #[test]
    fn idle_when_neither_signal_has_anything() {
        let got = mic_users(vec![], &[], 1, &no_ignores(), stem);
        assert!(got.is_empty());
        assert_eq!(describe(&got), "none");
    }

    #[test]
    fn busy_from_sessions_alone() {
        let s = [session(42, r"C:\Program Files\Teams\ms-teams.exe")];
        let got = mic_users(vec![], &s, 1, &no_ignores(), stem);
        assert_eq!(got, vec![("ms-teams".to_string(), Via::AudioSession)]);
        assert_eq!(describe(&got), "ms-teams (audio session)");
    }

    #[test]
    fn busy_from_registry_alone() {
        let got = mic_users(vec!["Zoom".into()], &[], 1, &no_ignores(), stem);
        assert_eq!(got, vec![("Zoom".to_string(), Via::Registry)]);
    }

    #[test]
    fn both_signals_merge_without_duplicates() {
        let s = [
            session(42, r"C:\x\Zoom.exe"),
            session(43, r"C:\x\chrome.exe"),
            session(44, r"C:\x\chrome.exe"),
        ];
        let got = mic_users(
            vec!["Zoom".into(), "Zoom".into()],
            &s,
            1,
            &no_ignores(),
            stem,
        );
        assert_eq!(
            got,
            vec![
                ("Zoom".to_string(), Via::Both),
                ("chrome".to_string(), Via::AudioSession)
            ]
        );
        assert_eq!(
            describe(&got),
            "Zoom (audio session + registry), chrome (audio session)"
        );
    }

    #[test]
    fn own_process_is_excluded() {
        let s = [session(7, r"C:\Program Files\Busyflag\busyflag.exe")];
        assert!(mic_users(vec![], &s, 7, &no_ignores(), stem).is_empty());
    }

    #[test]
    fn system_sounds_and_pid_zero_are_excluded() {
        let mut sys = session(99, r"C:\Windows\System32\svchost.exe");
        sys.system_sounds = true;
        let s = [sys, session(0, "")];
        assert!(mic_users(vec![], &s, 1, &no_ignores(), stem).is_empty());
    }

    #[test]
    fn ignored_apps_match_display_name_or_exe_file() {
        let cfg = Config {
            ignore_apps: vec!["Voice Access".into(), "assistant.exe".into()],
            ..no_ignores()
        };
        let s = [
            session(10, r"C:\x\voiceaccess.exe"),
            session(11, r"C:\x\assistant.exe"),
            session(12, r"C:\x\Zoom.exe"),
        ];
        let got = mic_users(vec![], &s, 1, &cfg, |p| {
            if p.ends_with("voiceaccess.exe") {
                "Voice Access".into()
            } else {
                stem(p)
            }
        });
        assert_eq!(names(got), vec!["Zoom"]);
    }

    #[test]
    fn ignored_devices_are_skipped() {
        let cfg = Config {
            ignore_devices: vec!["Virtual".into()],
            ..no_ignores()
        };
        let mut virt = session(10, r"C:\x\obs64.exe");
        virt.device = "CABLE Output (VB-Audio Virtual Cable)".into();
        let s = [virt, session(11, r"C:\x\Zoom.exe")];
        assert_eq!(names(mic_users(vec![], &s, 1, &cfg, stem)), vec!["Zoom"]);
    }

    #[test]
    fn unreadable_process_still_counts_as_busy() {
        let s = [session(1234, "")];
        assert_eq!(
            names(mic_users(vec![], &s, 1, &no_ignores(), stem)),
            vec!["pid 1234"]
        );
    }
}
