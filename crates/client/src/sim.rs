//! Reads iRacing's telemetry through its official SDK interface: a block of shared memory
//! the sim publishes for other programs. It is opened read-only, and the sim itself is
//! never touched.
//!
//! The layout is from the SDK's `irsdk_defines.h`. All numbers are little-endian.

use std::ptr;
use std::sync::atomic::{Ordering, fence};
use std::time::Duration;

use fuel_relay_core::race::RaceLeft;
use fuel_relay_core::telemetry::Sample;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Memory::{
    FILE_MAP_READ, MEM_COMMIT, MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    OpenFileMappingW, UnmapViewOfFile, VirtualQuery,
};

use crate::session::Session;

pub const MAP_NAME: &str = "Local\\IRSDKMemMapFileName";

// Offsets in `irsdk_header`.
const STATUS: usize = 4;
const SESSION_VERSION: usize = 12;
const SESSION_LEN: usize = 16;
const SESSION_OFFSET: usize = 20;
const NUM_VARS: usize = 24;
const VAR_HEADERS: usize = 28;
const NUM_BUFFERS: usize = 32;
const BUFFER_LEN: usize = 36;
/// Up to four entries: tick count, then where the buffer starts, then padding.
const BUFFERS: usize = 48;
const BUFFER_ENTRY: usize = 16;
const MAX_BUFFERS: usize = 4;

// `irsdk_varHeader`: type, offset, count, flags, then the name.
const VAR_HEADER_LEN: usize = 144;
const VAR_NAME: usize = 16;
const VAR_NAME_LEN: usize = 32;
const TYPE_BOOL: i32 = 1;
const TYPE_INT: i32 = 2;
const TYPE_FLOAT: i32 = 4;
const TYPE_DOUBLE: i32 = 5;

/// `irsdk_StateRacing`: from the green flag to the chequered flag. Practice counts too.
const STATE_RACING: i32 = 4;
/// `DisplayUnits`: 0 is English, 1 is metric.
const ENGLISH_UNITS: i32 = 0;
/// iRacing's values for "no limit" are 32767 laps and a week.
const UNLIMITED_LAPS: i32 = 32_767;
const UNLIMITED_TIME: f64 = 500_000.0;

/// Sanity limits, so odd data can't make us allocate a huge amount.
const MAX_VARS: usize = 4096;
const MAX_BLOCK: usize = 8 << 20;

/// If the sim crashes, its last values stay readable. This long without new ones means it's gone.
const FROZEN_AFTER: Duration = Duration::from_secs(10);
/// How often to look for the sim while it isn't running.
const REOPEN_EVERY: Duration = Duration::from_secs(1);

/// Everything the client needs from one moment.
#[derive(Clone, Debug)]
pub struct Frame {
    pub sample: Sample,
    pub session_num: i32,
    pub race: Option<RaceLeft>,
    /// The user has iRacing set to English units. Values here stay in litres.
    pub gallons: bool,
    pub session: Session,
}

/// Follows the sim as it starts, stops and restarts.
pub struct Sim {
    map_name: String,
    reader: Option<Reader>,
    next_open: Duration,
}

impl Sim {
    pub fn new(map_name: &str) -> Self {
        Self {
            map_name: map_name.into(),
            reader: None,
            next_open: Duration::ZERO,
        }
    }

    /// The newest values, or `None` while the sim isn't running. `now` is monotonic time.
    pub fn poll(&mut self, now: Duration) -> Option<Frame> {
        if self.reader.is_none() && now >= self.next_open {
            self.next_open = now + REOPEN_EVERY;
            self.reader = Reader::open(&self.map_name, now);
        }
        let reader = self.reader.as_mut()?;
        if reader.refresh(now).is_none() {
            self.reader = None;
            return None;
        }
        reader.frame.clone()
    }
}

struct Reader {
    view: View,
    vars: Vars,
    row: Vec<u8>,
    tick: Option<i32>,
    tick_changed: Duration,
    session_version: Option<i32>,
    session: Option<Session>,
    frame: Option<Frame>,
}

/// Where each value sits in a row.
struct Vars {
    is_on_track: usize,
    is_replay: usize,
    on_pit_road: usize,
    speed: usize,
    fuel: usize,
    lap_completed: usize,
    session_num: usize,
    session_time: usize,
    time_left: usize,
    total_laps: usize,
    state: usize,
    into_lap: usize,
    units: usize,
}

impl Reader {
    fn open(map_name: &str, now: Duration) -> Option<Self> {
        let view = View::open(map_name)?;
        if !view.is_connected() {
            return None;
        }
        let row = vec![0; view.size(BUFFER_LEN)?];
        let vars = Vars::find(&view, row.len())?;
        Some(Self {
            view,
            vars,
            row,
            tick: None,
            tick_changed: now,
            session_version: None,
            session: None,
            frame: None,
        })
    }

    /// Updates `frame` if there is anything new. `None` means the sim has gone.
    fn refresh(&mut self, now: Duration) -> Option<()> {
        if !self.view.is_connected() {
            return None;
        }
        self.refresh_session()?;
        if self.read_row()? {
            self.tick_changed = now;
            self.frame = self.session.clone().map(|session| Frame {
                sample: Sample {
                    is_on_track: self.row[self.vars.is_on_track] != 0,
                    is_replay: self.row[self.vars.is_replay] != 0,
                    team_session: session.team_racing,
                    speed: f32::from_le_bytes(self.bytes(self.vars.speed)),
                    fuel: f32::from_le_bytes(self.bytes(self.vars.fuel)),
                    lap_completed: i32::from_le_bytes(self.bytes(self.vars.lap_completed)),
                    session_time: f64::from_le_bytes(self.bytes(self.vars.session_time)),
                    on_pit_road: self.row[self.vars.on_pit_road] != 0,
                },
                session_num: i32::from_le_bytes(self.bytes(self.vars.session_num)),
                race: self.race(),
                gallons: i32::from_le_bytes(self.bytes(self.vars.units)) == ENGLISH_UNITS,
                session,
            });
        } else if now.saturating_sub(self.tick_changed) > FROZEN_AFTER {
            return None;
        }
        Some(())
    }

    fn race(&self) -> Option<RaceLeft> {
        if i32::from_le_bytes(self.bytes(self.vars.state)) != STATE_RACING {
            return None;
        }
        let time = f64::from_le_bytes(self.bytes(self.vars.time_left));
        let total_laps = i32::from_le_bytes(self.bytes(self.vars.total_laps));
        let completed = i32::from_le_bytes(self.bytes(self.vars.lap_completed));
        let into_lap = f32::from_le_bytes(self.bytes(self.vars.into_lap));
        Some(RaceLeft {
            time: (0.0..UNLIMITED_TIME).contains(&time).then_some(time as f32),
            laps: (1..UNLIMITED_LAPS)
                .contains(&total_laps)
                .then(|| (total_laps - completed.max(0)).max(0)),
            into_lap: if into_lap.is_finite() {
                into_lap.clamp(0.0, 1.0)
            } else {
                0.0
            },
        })
    }

    fn bytes<const N: usize>(&self, offset: usize) -> [u8; N] {
        std::array::from_fn(|i| self.row[offset + i])
    }

    /// Copies the newest row, unless we already have it. The sim may be writing at the same
    /// time, so a copy only counts if the row's tick is the same before and after.
    fn read_row(&mut self) -> Option<bool> {
        let buffers = self.view.size(NUM_BUFFERS)?.min(MAX_BUFFERS);
        for _ in 0..3 {
            let mut newest = None;
            for entry in (0..buffers).map(|i| BUFFERS + i * BUFFER_ENTRY) {
                newest = newest.max(Some((self.view.int(entry)?, entry)));
            }
            let (tick, entry) = newest?;
            if self.tick == Some(tick) {
                return Some(false);
            }
            fence(Ordering::Acquire);
            let start = self.view.size(entry + 4)?;
            self.view.copy(start, &mut self.row)?;
            fence(Ordering::Acquire);
            if self.view.int(entry)? == tick {
                self.tick = Some(tick);
                return Some(true);
            }
        }
        Some(false)
    }

    fn refresh_session(&mut self) -> Option<()> {
        let version = self.view.int(SESSION_VERSION)?;
        if self.session_version == Some(version) {
            return Some(());
        }
        let mut text = vec![0; self.view.size(SESSION_LEN)?];
        self.view.copy(self.view.size(SESSION_OFFSET)?, &mut text)?;
        fence(Ordering::Acquire);
        // If it changed while copying, the next poll tries again.
        if self.view.int(SESSION_VERSION)? == version {
            self.session_version = Some(version);
            if let Some(session) = Session::parse(&decode(&text)) {
                self.session = Some(session);
            }
        }
        Some(())
    }
}

impl Vars {
    fn find(view: &View, row_len: usize) -> Option<Self> {
        let count = view.size(NUM_VARS)?.min(MAX_VARS);
        let mut headers = vec![0; count * VAR_HEADER_LEN];
        view.copy(view.size(VAR_HEADERS)?, &mut headers)?;
        let find = |name: &str, kind: i32, len: usize| {
            let header = headers
                .as_chunks::<VAR_HEADER_LEN>()
                .0
                .iter()
                .find(|header| {
                    let field = &header[VAR_NAME..VAR_NAME + VAR_NAME_LEN];
                    field.split(|byte| *byte == 0).next() == Some(name.as_bytes())
                })?;
            let int = |at: usize| i32::from_le_bytes([0, 1, 2, 3].map(|i| header[at + i]));
            let offset = usize::try_from(int(4)).ok()?;
            (int(0) == kind && offset.checked_add(len)? <= row_len).then_some(offset)
        };
        Some(Self {
            is_on_track: find("IsOnTrack", TYPE_BOOL, 1)?,
            is_replay: find("IsReplayPlaying", TYPE_BOOL, 1)?,
            on_pit_road: find("OnPitRoad", TYPE_BOOL, 1)?,
            speed: find("Speed", TYPE_FLOAT, 4)?,
            fuel: find("FuelLevel", TYPE_FLOAT, 4)?,
            lap_completed: find("LapCompleted", TYPE_INT, 4)?,
            session_num: find("SessionNum", TYPE_INT, 4)?,
            session_time: find("SessionTime", TYPE_DOUBLE, 8)?,
            time_left: find("SessionTimeRemain", TYPE_DOUBLE, 8)?,
            total_laps: find("SessionLapsTotal", TYPE_INT, 4)?,
            state: find("SessionState", TYPE_INT, 4)?,
            into_lap: find("LapDistPct", TYPE_FLOAT, 4)?,
            units: find("DisplayUnits", TYPE_INT, 4)?,
        })
    }
}

/// The text ends at the first zero byte. If it isn't UTF-8, treat it as Latin-1, which has the
/// accented letters of western names.
fn decode(bytes: &[u8]) -> String {
    let text = bytes.split(|byte| *byte == 0).next().unwrap_or_default();
    match std::str::from_utf8(text) {
        Ok(text) => text.into(),
        Err(_) => text.iter().map(|byte| char::from(*byte)).collect(),
    }
}

/// A read-only view of the shared memory. Every read is bounds-checked.
struct View {
    handle: HANDLE,
    base: *const u8,
    len: usize,
}

impl View {
    fn open(name: &str) -> Option<Self> {
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SAFETY: `name` ends in a zero and outlives the call. Results are checked before use,
        // and `Drop` releases whatever was opened.
        unsafe {
            let handle = OpenFileMappingW(FILE_MAP_READ, 0, name.as_ptr());
            if handle.is_null() {
                return None;
            }
            let base = MapViewOfFile(handle, FILE_MAP_READ, 0, 0, 0).Value;
            let mut view = Self {
                handle,
                base: base.cast(),
                len: 0,
            };
            if base.is_null() {
                return None;
            }
            let mut info: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            if VirtualQuery(base, &mut info, size_of_val(&info)) == 0 {
                return None;
            }
            // Reading memory that is only reserved would crash.
            if info.State != MEM_COMMIT {
                return None;
            }
            view.len = info.RegionSize;
            Some(view)
        }
    }

    fn is_connected(&self) -> bool {
        self.int(STATUS).is_some_and(|status| status & 1 != 0)
    }

    fn int(&self, offset: usize) -> Option<i32> {
        let mut bytes = [0; 4];
        self.copy(offset, &mut bytes)?;
        Some(i32::from_le_bytes(bytes))
    }

    /// An integer used as a size or position.
    fn size(&self, offset: usize) -> Option<usize> {
        let size = usize::try_from(self.int(offset)?).ok()?;
        (size <= MAX_BLOCK).then_some(size)
    }

    fn copy(&self, offset: usize, into: &mut [u8]) -> Option<()> {
        if offset.checked_add(into.len())? > self.len {
            return None;
        }
        for (i, byte) in into.iter_mut().enumerate() {
            // SAFETY: the range was just checked against the mapped length. Reads are
            // volatile because the sim changes this memory while we read it.
            *byte = unsafe { ptr::read_volatile(self.base.add(offset + i)) };
        }
        Some(())
    }
}

impl Drop for View {
    fn drop(&mut self) {
        // SAFETY: both came from `open` and are released only here.
        unsafe {
            if !self.base.is_null() {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.base.cast_mut().cast(),
                });
            }
            CloseHandle(self.handle);
        }
    }
}
