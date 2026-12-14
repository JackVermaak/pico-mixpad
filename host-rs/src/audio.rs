//! Audio control. `Audio` is the interface the connection logic uses; `WindowsAudio` implements it
//! with the Windows Core Audio API (per-app ISimpleAudioVolume, microphone IAudioEndpointVolume).
//!
//! Targets in a knob's app list:
//!   "discord.exe"  a process name (case-insensitive)
//!   "@focused"     whatever app is in the foreground window
//!   "@system"      Windows system sounds

pub trait Audio {
    /// Change the volume of every matching app by `percent` (positive = louder).
    fn nudge(&mut self, targets: &[String], percent: f64);
    /// Mute or unmute every matching app (following the first one's current state).
    fn toggle_mute(&mut self, targets: &[String]);
    /// (volume 0-100, muted) of the first matching app, or (None, false) if none is playing.
    fn level(&mut self, targets: &[String]) -> (Option<f64>, bool);
    fn mic_muted(&mut self) -> Option<bool>;
    /// Returns the new state: Some(true) = muted, None = no microphone.
    fn toggle_mic(&mut self) -> Option<bool>;
    /// Process names of apps with an audio session, for the settings page suggestions.
    fn session_names(&mut self) -> Vec<String>;

    /// Active microphones (recording devices).
    fn mic_devices(&mut self) -> Vec<MicDevice> {
        Vec::new()
    }
    /// The Windows default microphone.
    fn default_mic(&mut self) -> Option<MicDevice> {
        None
    }
    /// Make this microphone the Windows default. True on success.
    fn set_default_mic(&mut self, _id: &str) -> bool {
        false
    }
    /// Name Windows remembers for a microphone, even one that's unplugged or turned off.
    fn mic_name(&mut self, _id: &str) -> Option<String> {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicDevice {
    pub id: String,
    pub name: String,
}

/// Every microphone in `cycle` other than the current one, in the order a "Switch mic" press
/// should try them: starting after the current default and wrapping round.
pub fn switch_order<'a>(cycle: &'a [String], current: Option<&str>) -> Vec<&'a String> {
    let start = current.and_then(|c| cycle.iter().position(|id| id == c)).map_or(0, |p| p + 1);
    (0..cycle.len())
        .map(|i| &cycle[(start + i) % cycle.len()])
        .filter(|id| Some(id.as_str()) != current)
        .collect()
}

/// Stand-in used where Windows audio isn't available (tests, non-Windows builds).
pub struct NoAudio;

impl Audio for NoAudio {
    fn nudge(&mut self, _: &[String], _: f64) {}
    fn toggle_mute(&mut self, _: &[String]) {}
    fn level(&mut self, _: &[String]) -> (Option<f64>, bool) {
        (None, false)
    }
    fn mic_muted(&mut self) -> Option<bool> {
        None
    }
    fn toggle_mic(&mut self) -> Option<bool> {
        None
    }
    fn session_names(&mut self) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(windows)]
pub use self::win::WindowsAudio;

#[cfg(test)]
mod tests {
    use super::switch_order;

    #[test]
    fn switch_order_skips_the_current_mic_and_wraps() {
        let cycle: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        let ids = |v: Vec<&String>| v.into_iter().cloned().collect::<Vec<_>>();
        assert_eq!(ids(switch_order(&cycle, Some("b"))), ["c", "a"]);
        assert_eq!(ids(switch_order(&cycle, Some("c"))), ["a", "b"]);
        assert_eq!(ids(switch_order(&cycle, Some("other"))), ["a", "b", "c"]);
        assert_eq!(ids(switch_order(&cycle, None)), ["a", "b", "c"]);
        assert!(switch_order(&[], Some("a")).is_empty());
    }
}

#[cfg(windows)]
#[allow(non_snake_case)] // COM method names follow the Windows headers
mod win {
    use std::time::{Duration, Instant};

    use std::ffi::c_void;

    use windows::core::{interface, Interface, IUnknown, IUnknown_Vtbl, GUID, HRESULT, PCWSTR, PWSTR};
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, S_OK};
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::{
        eCapture, eCommunications, eConsole, eMultimedia, eRender, ERole, IAudioSessionControl2,
        IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator,
        DEVICE_STATE_ACTIVE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

    use super::{Audio, MicDevice};

    // Windows has no documented way to change the default device. Every tool that does it
    // (Windows' own Sound settings, SoundSwitch, AudioDeviceCmdlets) uses this undocumented
    // interface, which has been stable since Windows 7. Only SetDefaultEndpoint is called;
    // the earlier methods are declared so it lands in the right vtable slot.
    const CLSID_POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

    #[interface("f8679f50-850a-41cf-9c72-430f290290c8")]
    unsafe trait IPolicyConfig: IUnknown {
        fn GetMixFormat(&self, id: PCWSTR, format: *mut *mut c_void) -> HRESULT;
        fn GetDeviceFormat(&self, id: PCWSTR, default: i32, format: *mut *mut c_void) -> HRESULT;
        fn ResetDeviceFormat(&self, id: PCWSTR) -> HRESULT;
        fn SetDeviceFormat(&self, id: PCWSTR, endpoint: *mut c_void, mix: *mut c_void) -> HRESULT;
        fn GetProcessingPeriod(&self, id: PCWSTR, default: i32, period: *mut i64, min: *mut i64) -> HRESULT;
        fn SetProcessingPeriod(&self, id: PCWSTR, period: *mut i64) -> HRESULT;
        fn GetShareMode(&self, id: PCWSTR, mode: *mut c_void) -> HRESULT;
        fn SetShareMode(&self, id: PCWSTR, mode: *mut c_void) -> HRESULT;
        fn GetPropertyValue(&self, id: PCWSTR, fx: i32, key: *const c_void, value: *mut c_void) -> HRESULT;
        fn SetPropertyValue(&self, id: PCWSTR, fx: i32, key: *const c_void, value: *mut c_void) -> HRESULT;
        fn SetDefaultEndpoint(&self, id: PCWSTR, role: ERole) -> HRESULT;
        fn SetEndpointVisibility(&self, id: PCWSTR, visible: i32) -> HRESULT;
    }

    fn device_info(device: &IMMDevice) -> Option<MicDevice> {
        unsafe {
            let raw = device.GetId().ok()?;
            let id = raw.to_string().ok();
            CoTaskMemFree(Some(raw.0 as *const c_void));
            let name = device
                .OpenPropertyStore(STGM_READ)
                .and_then(|store| store.GetValue(&PKEY_Device_FriendlyName))
                .map(|v| v.to_string())
                .unwrap_or_default();
            let id = id?;
            Some(MicDevice { name: if name.is_empty() { id.clone() } else { name }, id })
        }
    }

    const SESSION_CACHE: Duration = Duration::from_secs(1);
    const MIC_CACHE: Duration = Duration::from_secs(3);

    struct Session {
        /// Lower-case process name; None for the system sounds session.
        name: Option<String>,
        volume: ISimpleAudioVolume,
    }

    pub struct WindowsAudio {
        enumerator: IMMDeviceEnumerator,
        sessions: Vec<Session>,
        listed: Option<Instant>,
        mics: Vec<MicDevice>,
        mics_listed: Option<Instant>,
    }

    pub fn process_name(pid: u32) -> Option<String> {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
            let _ = CloseHandle(handle);
            ok.ok()?;
            let path = String::from_utf16_lossy(&buf[..len as usize]);
            path.rsplit(['\\', '/']).next().map(|n| n.to_lowercase())
        }
    }

    pub fn foreground_exe() -> Option<String> {
        unsafe {
            let hwnd: HWND = GetForegroundWindow();
            if hwnd.0.is_null() {
                return None;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            (pid != 0).then(|| process_name(pid)).flatten()
        }
    }

    impl WindowsAudio {
        /// Must be created on the thread that will use it (COM is initialised for that thread).
        pub fn new() -> windows::core::Result<Self> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                Ok(WindowsAudio { enumerator, sessions: Vec::new(), listed: None, mics: Vec::new(), mics_listed: None })
            }
        }

        fn list_sessions(&self) -> windows::core::Result<Vec<Session>> {
            let mut out = Vec::new();
            unsafe {
                let device = self.enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
                let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
                let list = manager.GetSessionEnumerator()?;
                for i in 0..list.GetCount()? {
                    let Ok(control) = list.GetSession(i) else { continue };
                    let Ok(control2) = control.cast::<IAudioSessionControl2>() else { continue };
                    let Ok(volume) = control.cast::<ISimpleAudioVolume>() else { continue };
                    let name = if control2.IsSystemSoundsSession() == S_OK {
                        None
                    } else {
                        match control2.GetProcessId().ok().and_then(process_name) {
                            Some(n) => Some(n),
                            None => continue, // process exited, or we may not read it
                        }
                    };
                    out.push(Session { name, volume });
                }
            }
            Ok(out)
        }

        fn sessions(&mut self) -> &[Session] {
            if self.listed.map_or(true, |t| t.elapsed() > SESSION_CACHE) {
                match self.list_sessions() {
                    Ok(s) => self.sessions = s,
                    Err(e) => {
                        log::warn!("listing audio sessions failed: {e}");
                        self.sessions.clear();
                    }
                }
                self.listed = Some(Instant::now());
            }
            &self.sessions
        }

        fn matching(&mut self, targets: &[String]) -> Vec<ISimpleAudioVolume> {
            let targets: Vec<String> = targets.iter().map(|t| t.to_lowercase()).collect();
            let mut names: Vec<String> = targets.iter().filter(|t| !t.starts_with('@')).cloned().collect();
            if targets.iter().any(|t| t == "@focused") {
                if let Some(fg) = foreground_exe() {
                    names.push(fg);
                }
            }
            let want_system = targets.iter().any(|t| t == "@system");
            self.sessions()
                .iter()
                .filter(|s| match &s.name {
                    None => want_system,
                    Some(n) => names.contains(n),
                })
                .map(|s| s.volume.clone())
                .collect()
        }

        fn list_mics(&self) -> Vec<MicDevice> {
            unsafe {
                let Ok(list) = self.enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else {
                    return Vec::new();
                };
                let count = list.GetCount().unwrap_or(0);
                (0..count).filter_map(|i| list.Item(i).ok()).filter_map(|d| device_info(&d)).collect()
            }
        }

        fn mic(&self) -> Option<IAudioEndpointVolume> {
            unsafe {
                let device = self.enumerator.GetDefaultAudioEndpoint(eCapture, eConsole).ok()?;
                device.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok()
            }
        }
    }

    impl Audio for WindowsAudio {
        fn nudge(&mut self, targets: &[String], percent: f64) {
            for v in self.matching(targets) {
                unsafe {
                    if let Ok(level) = v.GetMasterVolume() {
                        let new = (level as f64 + percent / 100.0).clamp(0.0, 1.0) as f32;
                        let _ = v.SetMasterVolume(new, std::ptr::null());
                    }
                }
            }
        }

        fn toggle_mute(&mut self, targets: &[String]) {
            let found = self.matching(targets);
            let Some(first) = found.first() else { return };
            unsafe {
                let muted = first.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                for v in &found {
                    let _ = v.SetMute(BOOL::from(!muted), std::ptr::null());
                }
            }
        }

        fn level(&mut self, targets: &[String]) -> (Option<f64>, bool) {
            match self.matching(targets).first() {
                None => (None, false),
                Some(v) => unsafe {
                    let vol = v.GetMasterVolume().map(|l| l as f64 * 100.0).ok();
                    let muted = v.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                    (vol, muted)
                },
            }
        }

        fn mic_muted(&mut self) -> Option<bool> {
            let mic = self.mic()?;
            unsafe { mic.GetMute().ok().map(|b| b.as_bool()) }
        }

        fn toggle_mic(&mut self) -> Option<bool> {
            let mic = self.mic()?;
            unsafe {
                let muted = !mic.GetMute().ok()?.as_bool();
                mic.SetMute(BOOL::from(muted), std::ptr::null()).ok()?;
                Some(muted)
            }
        }

        fn session_names(&mut self) -> Vec<String> {
            let mut names: Vec<String> = self.sessions().iter().filter_map(|s| s.name.clone()).collect();
            names.sort();
            names.dedup();
            names
        }

        fn mic_devices(&mut self) -> Vec<MicDevice> {
            if self.mics_listed.map_or(true, |t| t.elapsed() > MIC_CACHE) {
                self.mics = self.list_mics();
                self.mics_listed = Some(Instant::now());
            }
            self.mics.clone()
        }

        fn default_mic(&mut self) -> Option<MicDevice> {
            unsafe {
                let device = self.enumerator.GetDefaultAudioEndpoint(eCapture, eConsole).ok()?;
                device_info(&device)
            }
        }

        fn set_default_mic(&mut self, id: &str) -> bool {
            let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
            unsafe {
                let policy: IPolicyConfig = match CoCreateInstance(&CLSID_POLICY_CONFIG, None, CLSCTX_ALL) {
                    Ok(p) => p,
                    Err(e) => {
                        log::warn!("can't change the default microphone: {e}");
                        return false;
                    }
                };
                // Same as Windows' "Set as default device": all three roles.
                for role in [eConsole, eMultimedia, eCommunications] {
                    if let Err(e) = policy.SetDefaultEndpoint(PCWSTR(wide.as_ptr()), role).ok() {
                        log::warn!("Windows wouldn't make {id} the default microphone: {e}");
                        return false;
                    }
                }
                true
            }
        }

        fn mic_name(&mut self, id: &str) -> Option<String> {
            let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
            unsafe {
                let device = self.enumerator.GetDevice(PCWSTR(wide.as_ptr())).ok()?;
                device_info(&device).map(|d| d.name).filter(|n| n != id)
            }
        }
    }
}
