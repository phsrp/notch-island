//! Background workers: media session, audio, system stats and weather.

use std::collections::HashMap;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::{w, Result, PCWSTR, PWSTR};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as SessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
};
use windows::Storage::Streams::DataReader;
use windows::Win32::Foundation::{CloseHandle, FILETIME};
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::*;
use windows::Win32::NetworkManagement::IpHelper::{FreeMibTable, GetIfTable2, MIB_IF_TABLE2};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Com::*;
use windows::Win32::System::Performance::*;
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, GetTickCount64, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{GetSystemTimes, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};

#[derive(Clone, Default)]
pub struct Media {
    pub active: bool,
    pub title: String,
    pub artist: String,
    pub playing: bool,
    pub position: f64,
    pub duration: f64,
    pub sampled: Option<Instant>,
    /// Every app with media open, in the order first seen.
    pub sources: Vec<Source>,
    /// The id of the app this track comes from.
    pub source: String,
    pub art: Option<Arc<Vec<u8>>>,
    pub art_id: u64,
}

impl Media {
    pub fn now_position(&self) -> f64 {
        let extra = match (self.playing, self.sampled) {
            (true, Some(at)) => at.elapsed().as_secs_f64(),
            _ => 0.0,
        };
        let p = self.position + extra;
        if self.duration > 0.0 { p.clamp(0.0, self.duration) } else { p.max(0.0) }
    }
}

#[derive(Clone, Default)]
pub struct Source {
    pub id: String,
    pub name: String,
    /// Letters shown when the app's icon cannot be found.
    pub badge: String,
    /// Path of the app's program, empty when unknown.
    pub exe: String,
    pub playing: bool,
}

pub enum MediaCmd {
    PlayPause,
    Next,
    Prev,
    Seek(f64),
    /// Shows another app until something new starts playing.
    Select(String),
}

#[derive(Clone, Default)]
pub struct Weather {
    pub ok: bool,
    pub place: String,
    pub desc: String,
    pub temp: String,
    pub feels: String,
    pub humidity: String,
    pub wind: String,
    pub code: u32,
}

#[derive(Clone, Default)]
pub struct Stats {
    pub cpu: f32,
    pub gpu: Option<f32>,
    pub ram: f32,
    pub ram_used_gb: f32,
    pub ram_total_gb: f32,
    pub disk: f32,
    pub down_bps: f64,
    pub up_bps: f64,
    pub uptime_s: u64,
    pub battery: Option<u8>,
    pub charging: bool,
    pub mic: bool,
    pub camera: bool,
}

#[derive(Clone, Default)]
pub struct Audio {
    pub volume: f32,
    pub muted: bool,
    /// Bumped when volume or mute changes so the UI can pop up briefly.
    pub revision: u64,
    pub bands: [f32; 7],
}

#[derive(Default)]
pub struct Shared {
    pub media: Media,
    pub weather: Weather,
    pub stats: Stats,
    pub audio: Audio,
    pub weather_location: String,
    /// Set by the UI so the loopback analyser only runs while bars are visible.
    pub want_bands: bool,
}

pub type State = Arc<Mutex<Shared>>;

pub fn spawn(state: State, commands: Receiver<MediaCmd>) {
    let s = state.clone();
    std::thread::spawn(move || {
        com_init();
        media_loop(s, commands);
    });
    let s = state.clone();
    std::thread::spawn(move || {
        com_init();
        audio_loop(s);
    });
    let s = state.clone();
    std::thread::spawn(move || stats_loop(s));
    std::thread::spawn(move || weather_loop(state));
}

fn com_init() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

// ---------------------------------------------------------------- media

/// Which app to show, following the mod: a pick from the switcher lasts until
/// something new starts playing or that app goes away; otherwise the playing
/// app that started most recently, then whichever played last.
#[derive(Default)]
struct Tracker {
    order: Vec<String>,
    playing: HashMap<String, bool>,
    started: HashMap<String, u64>,
    sequence: u64,
    pick: Option<(String, u64)>,
    exes: HashMap<String, (String, u32)>,
}

impl Tracker {
    fn collect(&mut self, live: &[(String, bool)], current: &str) -> Vec<Source> {
        let alive = |id: &String| live.iter().any(|(l, _)| l == id);
        self.order.retain(alive);
        self.playing.retain(|id, _| alive(id));
        self.started.retain(|id, _| alive(id));
        self.exes.retain(|id, _| alive(id));
        let mut fresh = Vec::new();
        for (id, playing) in live {
            if !self.order.contains(id) {
                self.order.push(id.clone());
            }
            let was = self.playing.insert(id.clone(), *playing).unwrap_or(false);
            if *playing && !was {
                fresh.push(id.clone());
            }
        }
        // Of several starting at once, the one Windows calls current is newest.
        fresh.sort_by_key(|id| id == current);
        for id in fresh {
            self.sequence += 1;
            self.started.insert(id, self.sequence);
        }
        let order = self.order.clone();
        order
            .into_iter()
            .map(|id| {
                // Searching the process list is not free, so a miss is retried rarely.
                let entry = self.exes.entry(id.clone()).or_insert((String::new(), 0));
                if entry.0.is_empty() {
                    if entry.1 == 0 {
                        entry.0 = find_exe(&id).unwrap_or_default();
                        entry.1 = 8;
                    } else {
                        entry.1 -= 1;
                    }
                }
                let name = app_name(&id);
                Source {
                    badge: badge(&name),
                    exe: entry.0.clone(),
                    playing: self.playing.get(&id).copied().unwrap_or(false),
                    name,
                    id,
                }
            })
            .collect()
    }

    fn select(&mut self, id: String) {
        self.pick = Some((id, self.sequence));
    }

    fn choose(&mut self, current: &str) -> String {
        if let Some((id, since)) = &self.pick {
            if self.order.contains(id) && !self.started.values().any(|n| n > since) {
                return id.clone();
            }
            self.pick = None;
        }
        let rank = |id: &String| (self.playing.get(id) == Some(&true), self.started.get(id).copied().unwrap_or(0));
        match self.order.iter().max_by_key(|id| rank(id)) {
            Some(best) if rank(best) != (false, 0) => best.clone(),
            _ => current.to_string(),
        }
    }
}

fn app_name(id: &str) -> String {
    let lower = id.to_lowercase();
    for (part, name) in [("youtube", "YouTube"), ("spotify", "Spotify"), ("chrome", "Chrome"), ("edge", "Edge"), ("firefox", "Firefox"), ("vlc", "VLC"), ("zune", "Media Player")] {
        if lower.contains(part) {
            return name.to_string();
        }
    }
    let tail = id.rsplit(['!', '\\']).next().unwrap_or(id);
    let stem = tail.split('.').next().unwrap_or(tail);
    if stem.is_empty() { "Media".to_string() } else { stem.to_string() }
}

fn badge(name: &str) -> String {
    match name {
        "YouTube" => "YT".into(),
        "Spotify" => "SP".into(),
        "Chrome" => "CH".into(),
        "Edge" => "ED".into(),
        "Firefox" => "FF".into(),
        "VLC" => "VLC".into(),
        _ => name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default(),
    }
}

/// The running program behind a media session id, for its icon.
fn find_exe(id: &str) -> Option<String> {
    let id = id.to_lowercase();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut found: Option<(bool, u32)> = None;
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            let len = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(0);
            let base = String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase();
            let stem = base.trim_end_matches(".exe");
            let exact = id == base || id == stem;
            let loose = id.contains(&base)
                || (stem.len() >= 4 && id.contains(stem))
                || (base == "msedge.exe" && id.contains("edge"));
            if !base.is_empty() && (exact || (loose && found.is_none())) {
                found = Some((exact, entry.th32ProcessID));
                if exact {
                    break;
                }
            }
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, found?.1).ok()?;
        let mut path = [0u16; 260];
        let mut len = path.len() as u32;
        let named = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(path.as_mut_ptr()), &mut len);
        let _ = CloseHandle(process);
        named.ok()?;
        Some(String::from_utf16_lossy(&path[..len as usize]))
    }
}

fn media_loop(state: State, commands: Receiver<MediaCmd>) {
    let mut manager: Option<SessionManager> = None;
    let mut tracker = Tracker::default();
    let mut art_key = String::new();
    let mut art: Option<Arc<Vec<u8>>> = None;
    let mut art_id = 0u64;
    let mut art_tries = 0;
    loop {
        if manager.is_none() {
            manager = SessionManager::RequestAsync().and_then(|op| op.get()).ok();
        }
        let mut command = commands.recv_timeout(Duration::from_millis(500)).ok();
        let Some(m) = manager.as_ref() else {
            std::thread::sleep(Duration::from_secs(2));
            continue;
        };
        let id_of = |s: &Session| s.SourceAppUserModelId().map(|id| id.to_string()).unwrap_or_default();
        let sessions: Vec<(String, Session)> = m
            .GetSessions()
            .map(|list| list.into_iter().map(|s| (id_of(&s), s)).filter(|(id, _)| !id.is_empty()).collect())
            .unwrap_or_default();
        let current = m.GetCurrentSession().map(|s| id_of(&s)).unwrap_or_default();
        let mut live: Vec<(String, bool)> = Vec::new();
        for (id, session) in &sessions {
            let playing = session
                .GetPlaybackInfo()
                .and_then(|i| i.PlaybackStatus())
                .is_ok_and(|s| s == PlaybackStatus::Playing);
            match live.iter_mut().find(|(l, _)| l == id) {
                Some(entry) => entry.1 |= playing,
                None => live.push((id.clone(), playing)),
            }
        }
        let sources = tracker.collect(&live, &current);
        if let Some(MediaCmd::Select(id)) = &command {
            tracker.select(id.clone());
            command = None;
        }
        let chosen = tracker.choose(&current);
        let session = sessions
            .iter()
            .find(|(id, _)| *id == chosen)
            .map(|(_, s)| s.clone())
            .or_else(|| m.GetCurrentSession().ok());
        let Some(session) = session else {
            state.lock().unwrap().media = Media::default();
            continue;
        };
        if let Some(command) = &command {
            let _ = match command {
                MediaCmd::PlayPause => session.TryTogglePlayPauseAsync().and_then(|o| o.get()),
                MediaCmd::Next => session.TrySkipNextAsync().and_then(|o| o.get()),
                MediaCmd::Prev => session.TrySkipPreviousAsync().and_then(|o| o.get()),
                MediaCmd::Seek(t) => session
                    .TryChangePlaybackPositionAsync((*t * 10_000_000.0) as i64)
                    .and_then(|o| o.get()),
                MediaCmd::Select(_) => Ok(true),
            };
            std::thread::sleep(Duration::from_millis(150));
        }
        let source = id_of(&session);
        let mut media = read_session(&session).unwrap_or_default();
        // An app with no track name still needs the player, or the switcher would vanish with it.
        if !media.active && sources.len() > 1 {
            media.active = true;
            media.title = app_name(&source);
        }
        if !media.active {
            state.lock().unwrap().media = Media::default();
            continue;
        }
        let key = format!("{source}\u{1}{}\u{1}{}", media.artist, media.title);
        if key != art_key {
            art_key = key;
            art = None;
            art_tries = 0;
            art_id += 1;
        }
        // Players often publish the thumbnail a moment after the title.
        if art.is_none() && art_tries < 8 {
            art_tries += 1;
            if let Ok(bytes) = read_art(&session) {
                art = Some(Arc::new(bytes));
                art_id += 1;
            }
        }
        media.art = art.clone();
        media.art_id = art_id;
        media.source = source;
        media.sources = sources;
        state.lock().unwrap().media = media;
    }
}

fn read_session(session: &Session) -> Result<Media> {
    let props = session.TryGetMediaPropertiesAsync()?.get()?;
    let timeline = session.GetTimelineProperties()?;
    let playing = session.GetPlaybackInfo()?.PlaybackStatus()? == PlaybackStatus::Playing;
    let start = timeline.StartTime()?.Duration;
    let mut position = (timeline.Position()?.Duration - start) as f64 / 1e7;
    let duration = (timeline.EndTime()?.Duration - start) as f64 / 1e7;
    // LastUpdatedTime is in 100 ns ticks since 1601, the same base as FILETIME.
    let updated = timeline.LastUpdatedTime()?.UniversalTime;
    if playing && updated > 0 {
        let now = unsafe { windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime() };
        let age = (filetime(now) as i64 - updated) as f64 / 1e7;
        if (0.0..86_400.0).contains(&age) {
            position += age;
        }
    }
    let title = props.Title()?.to_string();
    Ok(Media {
        active: !title.is_empty(),
        artist: props.Artist()?.to_string(),
        title,
        playing,
        position,
        duration,
        sampled: Some(Instant::now()),
        ..Media::default()
    })
}

fn read_art(session: &Session) -> Result<Vec<u8>> {
    let props = session.TryGetMediaPropertiesAsync()?.get()?;
    let stream = props.Thumbnail()?.OpenReadAsync()?.get()?;
    let size = stream.Size()?.min(8 * 1024 * 1024) as u32;
    let reader = DataReader::CreateDataReader(&stream)?;
    let loaded = reader.LoadAsync(size)?.get()?;
    let mut bytes = vec![0u8; loaded as usize];
    reader.ReadBytes(&mut bytes)?;
    Ok(bytes)
}

// ---------------------------------------------------------------- audio

struct Loopback {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    channels: usize,
    rate: f32,
}

impl Drop for Loopback {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

unsafe fn open_loopback(device: &IMMDevice) -> Result<Loopback> {
    let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
    let format = client.GetMixFormat()?;
    let channels = (*format).nChannels as usize;
    let rate = (*format).nSamplesPerSec as f32;
    let bits = (*format).wBitsPerSample;
    let init = client.Initialize(
        AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_LOOPBACK,
        2_000_000,
        0,
        format,
        None,
    );
    CoTaskMemFree(Some(format as *const _));
    init?;
    // The shared-mode mix format is 32-bit float on current Windows.
    if bits != 32 || channels == 0 {
        return Err(windows::core::Error::from(windows::Win32::Foundation::E_FAIL));
    }
    let capture: IAudioCaptureClient = client.GetService()?;
    client.Start()?;
    Ok(Loopback { client, capture, channels, rate })
}

fn goertzel(samples: &[f32], rate: f32, freq: f32) -> f32 {
    let k = 2.0 * (std::f32::consts::TAU * freq / rate).cos();
    let (mut s1, mut s2) = (0.0f32, 0.0f32);
    for (i, x) in samples.iter().enumerate() {
        let hann = 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / samples.len() as f32).cos();
        let s0 = x * hann + k * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    (s1 * s1 + s2 * s2 - k * s1 * s2).max(0.0).sqrt() / samples.len() as f32
}

fn audio_loop(state: State) {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                Ok(e) => e,
                Err(_) => return,
            };
        let mut endpoint: Option<IAudioEndpointVolume> = None;
        let mut loopback: Option<Loopback> = None;
        let mut opened = Instant::now() - Duration::from_secs(10);
        let mut window: Vec<f32> = Vec::new();
        let mut peak = 0.001f32;
        let mut first = true;
        loop {
            // Reopen periodically so a changed default device is picked up.
            if opened.elapsed() > Duration::from_secs(5) {
                opened = Instant::now();
                loopback = None;
                endpoint = None;
                if let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
                    endpoint = device.Activate(CLSCTX_ALL, None).ok();
                    if state.lock().unwrap().want_bands {
                        loopback = open_loopback(&device).ok();
                    }
                }
            }
            let want = state.lock().unwrap().want_bands;
            if want && loopback.is_none() {
                if let Ok(device) = enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
                    loopback = open_loopback(&device).ok();
                }
            } else if !want {
                loopback = None;
            }
            if let Some(ep) = &endpoint {
                if let (Ok(v), Ok(m)) = (ep.GetMasterVolumeLevelScalar(), ep.GetMute()) {
                    let mut s = state.lock().unwrap();
                    let changed = (s.audio.volume - v).abs() > 0.004 || s.audio.muted != m.as_bool();
                    s.audio.volume = v;
                    s.audio.muted = m.as_bool();
                    if changed && !first {
                        s.audio.revision += 1;
                    }
                    first = false;
                }
            }
            if let Some(lb) = &loopback {
                while matches!(lb.capture.GetNextPacketSize(), Ok(n) if n > 0) {
                    let mut data = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    if lb.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None).is_err() {
                        break;
                    }
                    let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                    let floats =
                        std::slice::from_raw_parts(data as *const f32, frames as usize * lb.channels);
                    for frame in floats.chunks(lb.channels) {
                        window.push(if silent { 0.0 } else { frame[0] });
                    }
                    let _ = lb.capture.ReleaseBuffer(frames);
                }
                if window.len() > 1024 {
                    window.drain(..window.len() - 1024);
                }
                let mut bands = [0.0f32; 7];
                if window.len() == 1024 {
                    for (i, f) in [70.0, 160.0, 350.0, 800.0, 1800.0, 4000.0, 9000.0].iter().enumerate() {
                        // Higher bands carry less energy, so tilt them up.
                        bands[i] = goertzel(&window, lb.rate, *f) * (1.0 + i as f32 * 0.6);
                    }
                }
                // Auto gain: quiet system volume still moves the bars.
                let loudest = bands.iter().cloned().fold(0.0, f32::max);
                peak = (peak * 0.985).max(loudest).max(0.0004);
                for b in &mut bands {
                    *b = (*b / peak).clamp(0.0, 1.0).powf(0.7);
                }
                state.lock().unwrap().audio.bands = bands;
                window.clear_if_stale(lb);
            } else {
                window.clear();
                state.lock().unwrap().audio.bands = [0.0; 7];
            }
            std::thread::sleep(Duration::from_millis(if loopback.is_some() { 30 } else { 150 }));
        }
    }
}

/// Loopback delivers no packets at all during silence; drop old audio then.
trait ClearIfStale {
    fn clear_if_stale(&mut self, lb: &Loopback);
}

impl ClearIfStale for Vec<f32> {
    fn clear_if_stale(&mut self, lb: &Loopback) {
        let idle = unsafe { matches!(lb.capture.GetNextPacketSize(), Ok(0)) };
        if idle && self.len() == 1024 {
            self.drain(..256);
        }
    }
}

// ---------------------------------------------------------------- system

fn filetime(f: FILETIME) -> u64 {
    ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64
}

fn cpu_times() -> (u64, u64) {
    let (mut idle, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
    unsafe {
        let _ = GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user));
    }
    (filetime(idle), filetime(kernel) + filetime(user))
}

fn net_bytes() -> (u64, u64) {
    let (mut down, mut up) = (0u64, 0u64);
    unsafe {
        let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
        if GetIfTable2(&mut table).0 != 0 || table.is_null() {
            return (0, 0);
        }
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
        for row in rows {
            // Bit 0 of the flags marks real hardware, which skips filter and
            // virtual adapters that would count the same bytes twice.
            let hardware = row.InterfaceAndOperStatusFlags._bitfield & 1 != 0;
            if hardware && row.OperStatus == IfOperStatusUp {
                down += row.InOctets;
                up += row.OutOctets;
            }
        }
        FreeMibTable(table as *const _);
    }
    (down, up)
}

struct Gpu {
    query: isize,
    counter: isize,
}

impl Gpu {
    fn open() -> Option<Gpu> {
        unsafe {
            let mut query = 0isize;
            if PdhOpenQueryW(PCWSTR::null(), 0, &mut query) != 0 {
                return None;
            }
            let mut counter = 0isize;
            let path = w!("\\GPU Engine(*engtype_3D)\\Utilization Percentage");
            if PdhAddEnglishCounterW(query, path, 0, &mut counter) != 0 {
                return None;
            }
            PdhCollectQueryData(query);
            Some(Gpu { query, counter })
        }
    }

    fn read(&self) -> Option<f32> {
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return None;
            }
            let (mut size, mut count) = (0u32, 0u32);
            PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_DOUBLE, &mut size, &mut count, None);
            if size == 0 {
                return None;
            }
            // u64 storage keeps the item array correctly aligned.
            let mut buffer = vec![0u64; (size as usize + 7) / 8];
            let items = buffer.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
            if PdhGetFormattedCounterArrayW(self.counter, PDH_FMT_DOUBLE, &mut size, &mut count, Some(items)) != 0 {
                return None;
            }
            let total: f64 = std::slice::from_raw_parts(items, count as usize)
                .iter()
                .map(|i| i.FmtValue.Anonymous.doubleValue)
                .sum();
            Some(total.clamp(0.0, 100.0) as f32)
        }
    }
}

/// True when any app holds the device right now, per Windows' consent store.
fn capability_in_use(device: &str) -> bool {
    let path = format!(
        "Software\\Microsoft\\Windows\\CurrentVersion\\CapabilityAccessManager\\ConsentStore\\{device}"
    );
    scan_consent(HKEY_CURRENT_USER, &path, 0)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn scan_consent(root: HKEY, path: &str, depth: u32) -> bool {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(root, PCWSTR(wide(path).as_ptr()), 0, KEY_READ, &mut key).is_err() {
            return false;
        }
        let read = |name: PCWSTR| -> Option<u64> {
            let mut value = 0u64;
            let mut len = 8u32;
            RegQueryValueExW(key, name, None, None, Some(&mut value as *mut u64 as *mut u8), Some(&mut len))
                .is_ok()
                .then_some(value)
        };
        let mut busy = read(w!("LastUsedTimeStop")) == Some(0)
            && read(w!("LastUsedTimeStart")).is_some_and(|t| t > 0);
        let mut index = 0;
        while !busy && depth < 2 {
            let mut name = [0u16; 512];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(key, index, PWSTR(name.as_mut_ptr()), &mut len, None, PWSTR::null(), None, None)
                .is_err()
            {
                break;
            }
            let child = String::from_utf16_lossy(&name[..len as usize]);
            busy = scan_consent(key, &child, depth + 1);
            index += 1;
        }
        let _ = RegCloseKey(key);
        busy
    }
}

fn stats_loop(state: State) {
    let gpu = Gpu::open();
    let mut cpu_last = cpu_times();
    let mut net_last = net_bytes();
    let mut at = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(1000));
        let mut s = Stats::default();
        let cpu = cpu_times();
        let total = cpu.1.saturating_sub(cpu_last.1);
        if total > 0 {
            let idle = cpu.0.saturating_sub(cpu_last.0);
            s.cpu = (100.0 * (1.0 - idle as f32 / total as f32)).clamp(0.0, 100.0);
        }
        cpu_last = cpu;
        let net = net_bytes();
        let secs = at.elapsed().as_secs_f64().max(0.001);
        at = Instant::now();
        s.down_bps = net.0.saturating_sub(net_last.0) as f64 * 8.0 / secs;
        s.up_bps = net.1.saturating_sub(net_last.1) as f64 * 8.0 / secs;
        net_last = net;
        unsafe {
            let mut mem = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
            if GlobalMemoryStatusEx(&mut mem).is_ok() {
                s.ram = mem.dwMemoryLoad as f32;
                s.ram_total_gb = mem.ullTotalPhys as f32 / 1073741824.0;
                s.ram_used_gb = (mem.ullTotalPhys - mem.ullAvailPhys) as f32 / 1073741824.0;
            }
            let (mut size, mut free) = (0u64, 0u64);
            if GetDiskFreeSpaceExW(w!("C:\\"), None, Some(&mut size), Some(&mut free)).is_ok() && size > 0 {
                s.disk = 100.0 * (1.0 - free as f32 / size as f32);
            }
            s.uptime_s = GetTickCount64() / 1000;
            let mut power = SYSTEM_POWER_STATUS::default();
            if GetSystemPowerStatus(&mut power).is_ok() {
                // Flag 128 means there is no battery at all.
                if power.BatteryFlag & 128 == 0 && power.BatteryLifePercent <= 100 {
                    s.battery = Some(power.BatteryLifePercent);
                }
                s.charging = power.ACLineStatus == 1;
            }
        }
        s.gpu = gpu.as_ref().and_then(|g| g.read());
        s.mic = capability_in_use("microphone");
        s.camera = capability_in_use("webcam");
        state.lock().unwrap().stats = s;
    }
}

// ---------------------------------------------------------------- weather

fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn fetch_weather(location: &str) -> Option<Weather> {
    let url = format!("https://wttr.in/{}?format=j1", encode(location));
    let body = ureq::get(&url).timeout(Duration::from_secs(15)).call().ok()?.into_string().ok()?;
    let json: serde_json::Value = serde_json::from_str(&body).ok()?;
    let now = &json["current_condition"][0];
    let text = |v: &serde_json::Value| v.as_str().unwrap_or("").to_string();
    let place = if location.is_empty() {
        text(&json["nearest_area"][0]["areaName"][0]["value"])
    } else {
        location.split(',').next().unwrap_or(location).trim().to_string()
    };
    Some(Weather {
        ok: true,
        place,
        desc: text(&now["weatherDesc"][0]["value"]).trim().to_string(),
        temp: text(&now["temp_C"]),
        feels: text(&now["FeelsLikeC"]),
        humidity: text(&now["humidity"]),
        wind: format!("{} km/h {}", text(&now["windspeedKmph"]), text(&now["winddir16Point"])),
        code: text(&now["weatherCode"]).parse().unwrap_or(0),
    })
}

fn weather_loop(state: State) {
    let mut next = Instant::now();
    let mut last_location: Option<String> = None;
    loop {
        let location = state.lock().unwrap().weather_location.clone();
        if Instant::now() >= next || last_location.as_ref() != Some(&location) {
            last_location = Some(location.clone());
            match fetch_weather(&location) {
                Some(w) => {
                    state.lock().unwrap().weather = w;
                    next = Instant::now() + Duration::from_secs(15 * 60);
                }
                None => next = Instant::now() + Duration::from_secs(60),
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}
