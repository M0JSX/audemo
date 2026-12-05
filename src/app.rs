//! Application state, documents, undo history and the action dispatcher.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::dsp::effects::{self, Ctx, EffectDef, NoiseProfile};
use crate::dsp::params::Params;
use crate::audio::Audio;
use crate::dsp::resample::{remap_channels, resample_channels};
use crate::dsp::util::{db_to_lin, format_time};
use crate::engine::{Buffer, Engine, StreamBuf, BROWSER_TAG, PREVIEW_TAG};
use crate::liverack::{LiveRack, RackSettings};
use crate::export::{self, Container, ExportSettings};
use crate::io;
use crate::prefs::Prefs;

static UNDO_LEVELS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(60);

/// Undo steps kept per file and per session (Preferences > Memory).
pub fn undo_levels() -> usize {
    UNDO_LEVELS.load(std::sync::atomic::Ordering::Relaxed)
}

/// The time display format of `p` (Preferences > Time Display).
pub fn time_style_for(p: &Prefs) -> crate::dsp::util::TimeStyle {
    use crate::dsp::util::TimeStyle as T;
    use crate::prefs::TimeFormat as F;
    let frames = |fps: f64, nominal: u32, drop: bool| T::Frames { fps, nominal, drop, hours: true };
    match p.time_format {
        F::Decimal => T::Decimal,
        F::Cd75 => T::Frames { fps: 75.0, nominal: 75, drop: false, hours: false },
        F::Smpte30 => frames(30.0, 30, false),
        F::Smpte2997Drop => frames(30000.0 / 1001.0, 30, true),
        F::Smpte2997 => frames(30000.0 / 1001.0, 30, false),
        F::Smpte25 => frames(25.0, 25, false),
        F::Smpte24 => frames(24.0, 24, false),
        F::Samples => T::Samples,
        F::BarsBeats => T::Bars { tempo: p.tempo as f64, per_bar: p.beats_per_bar },
        F::Custom => frames(p.custom_fps as f64, p.custom_fps.round().max(1.0) as u32, false),
    }
}
pub const SAMPLE_RATES: [u32; 10] = [8000, 11025, 16000, 22050, 32000, 44100, 48000, 88200, 96000, 192000];

pub use crate::export::{Marker, MarkerKind};

#[derive(Clone)]
pub struct Snapshot {
    pub label: String,
    pub audio: Audio,
    pub sample_rate: u32,
    pub sel: Option<(usize, usize)>,
    pub cursor: usize,
    pub markers: Vec<Marker>,
}

pub struct SpecTex {
    /// (version, view start, view end, columns, (fft, window, dB range, log)).
    pub key: (u64, i64, i64, usize, (usize, u8, i32, bool)),
    pub tex: egui::TextureHandle,
}

pub struct Document {
    pub id: u64,
    pub name: String,
    pub path: Option<PathBuf>,
    pub origin: String,
    /// The samples: chunked, shared with undo steps, partly on disk when large.
    pub audio: Audio,
    pub sample_rate: u32,
    pub source_bits: Option<u32>,
    pub version: u64,
    pub undo: Vec<Snapshot>,
    pub redo: Vec<Snapshot>,
    pub view_start: f64,
    pub view_end: f64,
    pub amp_zoom: f32,
    pub cursor: usize,
    pub sel: Option<(usize, usize)>,
    pub markers: Vec<Marker>,
    pub dirty: bool,
    pub active_ch: Vec<bool>,
    pub spec: Vec<Option<SpecTex>>,
    /// Spectral (time × frequency) selection.
    pub spec_sel: Option<crate::dsp::spectral::SpecShape>,
    /// Length (in this file's samples) of a recording in progress.
    pub pending: usize,
    pub recording: bool,
    /// Title, artist and the other tags written when the file is saved.
    pub meta: export::Metadata,
    /// Format settings from the last Save As, reused by Save.
    pub export: Option<ExportSettings>,
    /// Playlist panel: range markers to play in order.
    pub playlist: Vec<crate::markers_ui::PlaylistItem>,
}

impl Document {
    pub fn new(id: u64, name: String, path: Option<PathBuf>, audio: impl Into<Audio>, sample_rate: u32, bits: Option<u32>, origin: &str) -> Self {
        let audio: Audio = audio.into();
        let n_ch = audio.n_ch();
        let len = audio.len();
        Document {
            id,
            name,
            path,
            origin: origin.to_string(),
            audio,
            sample_rate,
            source_bits: bits,
            version: 1,
            undo: Vec::new(),
            redo: Vec::new(),
            view_start: 0.0,
            view_end: (len.max(sample_rate as usize)) as f64,
            amp_zoom: 1.0,
            cursor: 0,
            sel: None,
            markers: Vec::new(),
            dirty: false,
            active_ch: vec![true; n_ch],
            spec: Vec::new(),
            spec_sel: None,
            pending: 0,
            recording: false,
            meta: export::Metadata::default(),
            export: None,
            playlist: Vec::new(),
        }
    }

    /// A document for a file just read from disk, with its tags and markers.
    pub fn from_decoded(id: u64, name: String, path: PathBuf, dec: io::Decoded) -> Self {
        let mut d = Document::new(id, name, Some(path), dec.audio, dec.sample_rate, dec.bits, "Open");
        d.meta = dec.meta;
        d.markers = dec
            .markers
            .into_iter()
            .enumerate()
            .map(|(i, mut m)| {
                if m.name.trim().is_empty() {
                    m.name = format!("Marker {:02}", i + 1);
                }
                m
            })
            .collect();
        d
    }

    /// Settings for saving straight back to the file's own path, if that
    /// needs no questions: lossless files always, lossy ones once Save As
    /// has chosen their encoding.
    pub fn direct_save(&self) -> Option<ExportSettings> {
        let c = self.path.as_deref().and_then(Container::from_path)?;
        match self.export {
            Some(s) if s.container == c => Some(s),
            _ if !c.lossy() => Some(ExportSettings::for_source(c, self.source_bits)),
            _ => None,
        }
    }

    /// Settings to offer in Save As.
    pub fn save_as_settings(&self) -> ExportSettings {
        self.export.unwrap_or_else(|| {
            let c = self.path.as_deref().and_then(Container::from_path).unwrap_or(Container::Wav);
            ExportSettings::for_source(c, self.source_bits)
        })
    }

    pub fn len(&self) -> usize {
        self.audio.len()
    }

    pub fn n_ch(&self) -> usize {
        self.audio.n_ch()
    }

    pub fn sel_range(&self) -> Option<(usize, usize)> {
        self.sel.filter(|(a, b)| b > a)
    }

    /// Selection, or the whole file when nothing is selected.
    pub fn target_range(&self) -> (usize, usize) {
        self.sel_range().unwrap_or((0, self.len()))
    }

    fn snapshot(&self, label: String) -> Snapshot {
        Snapshot {
            label,
            audio: self.audio.clone(),
            sample_rate: self.sample_rate,
            sel: self.sel,
            cursor: self.cursor,
            markers: self.markers.clone(),
        }
    }

    fn restore(&mut self, s: Snapshot) {
        self.spec_sel = None;
        self.audio = s.audio;
        self.sample_rate = s.sample_rate;
        self.sel = s.sel;
        self.cursor = s.cursor;
        self.markers = s.markers;
        self.version += 1;
        self.dirty = true;
        self.fix_channels();
        self.clamp_view();
    }

    pub fn push_undo(&mut self, label: &str) {
        self.undo.push(self.snapshot(label.to_string()));
        let keep = undo_levels();
        if self.undo.len() > keep {
            let excess = self.undo.len() - keep;
            self.undo.drain(..excess);
        }
        self.redo.clear();
    }

    pub fn undo(&mut self) -> Option<String> {
        let s = self.undo.pop()?;
        let label = s.label.clone();
        self.redo.push(self.snapshot(label.clone()));
        self.restore(s);
        Some(label)
    }

    pub fn redo(&mut self) -> Option<String> {
        let s = self.redo.pop()?;
        let label = s.label.clone();
        self.undo.push(self.snapshot(label.clone()));
        self.restore(s);
        Some(label)
    }

    pub fn set_audio(&mut self, audio: impl Into<Audio>) {
        self.audio = audio.into();
        self.version += 1;
        self.dirty = true;
        self.fix_channels();
        self.clamp_view();
    }

    fn fix_channels(&mut self) {
        let n = self.n_ch();
        if self.active_ch.len() != n {
            self.active_ch = vec![true; n];
        }
    }

    pub fn max_span(&self) -> f64 {
        let base = (self.len() + self.pending).max(64) as f64;
        if self.recording {
            // Keep a steady 30 s window while recording into a short file.
            base.max(self.sample_rate as f64 * 30.0)
        } else {
            base
        }
    }

    pub fn clamp_view(&mut self) {
        let len = self.len();
        let max = self.max_span();
        let mut span = (self.view_end - self.view_start).clamp(16.0, max);
        if !span.is_finite() {
            span = max;
        }
        let mut start = self.view_start.max(0.0);
        if start + span > max {
            start = (max - span).max(0.0);
        }
        self.view_start = start;
        self.view_end = start + span;
        self.cursor = self.cursor.min(len);
        if let Some((a, b)) = self.sel {
            let (a, b) = (a.min(len), b.min(len));
            self.sel = if b > a { Some((a, b)) } else { None };
        }
        for m in self.markers.iter_mut() {
            m.pos = m.pos.min(len);
            m.len = m.len.min(len - m.pos);
        }
    }

    pub fn zoom(&mut self, factor: f64, anchor: f64) {
        let span = self.view_end - self.view_start;
        let new_span = (span * factor).clamp(16.0, self.max_span());
        let t = if span > 0.0 { (anchor - self.view_start) / span } else { 0.5 };
        self.view_start = anchor - new_span * t;
        self.view_end = self.view_start + new_span;
        self.clamp_view();
    }

    pub fn zoom_full(&mut self) {
        self.view_start = 0.0;
        self.view_end = self.max_span();
    }

    pub fn zoom_to(&mut self, a: usize, b: usize) {
        let pad = ((b - a) as f64 * 0.05).max(8.0);
        self.view_start = a as f64 - pad;
        self.view_end = b as f64 + pad;
        self.clamp_view();
    }

    pub fn display_name(&self) -> String {
        if self.dirty {
            format!("{} *", self.name)
        } else {
            self.name.clone()
        }
    }

    pub fn format_label(&self) -> String {
        let bits = match self.source_bits {
            Some(b) => format!("{b}-bit"),
            None => "32-bit (float)".into(),
        };
        let ch = match self.n_ch() {
            1 => "Mono".to_string(),
            2 => "Stereo".to_string(),
            6 => "5.1".to_string(),
            8 => "7.1".to_string(),
            n => format!("{n} ch"),
        };
        format!("{} Hz • {} • {}", self.sample_rate, bits, ch)
    }

    /// Shift markers after `at` by `delta` samples (for inserts/deletes).
    pub fn shift_markers(&mut self, at: usize, removed: usize, inserted: usize) {
        self.markers = self.markers.iter().filter_map(|m| m.after_edit(at, removed, inserted)).collect();
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tool {
    Selection,
    Hand,
    /// Rectangular spectral selection.
    Marquee,
    /// Freehand spectral selection.
    Lasso,
    /// Paint a spectral selection.
    Brush,
    /// Paint over a problem and it is healed when you let go.
    SpotHeal,
}

impl Tool {
    pub fn spectral(self) -> bool {
        matches!(self, Tool::Marquee | Tool::Lasso | Tool::Brush | Tool::SpotHeal)
    }
}

/// Panels in the workspace, grouped into tabbed frames like Audition's
/// default workspace.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Panel {
    Files,
    Favorites,
    MediaBrowser,
    EffectsRack,
    Markers,
    Properties,
    History,
    MatchLoudness,
    Levels,
    FrequencyAnalysis,
    PhaseMeter,
    Diagnostics,
    BatchProcess,
    Metadata,
    Playlist,
    EssentialSound,
}

impl Panel {
    pub const TOP: [Panel; 2] = [Panel::Files, Panel::Favorites];
    pub const MIDDLE: [Panel; 9] = [Panel::MediaBrowser, Panel::EffectsRack, Panel::EssentialSound, Panel::Markers, Panel::Playlist, Panel::Properties, Panel::Metadata, Panel::Diagnostics, Panel::BatchProcess];
    pub const BOTTOM: [Panel; 2] = [Panel::History, Panel::MatchLoudness];
    pub const METERS: [Panel; 3] = [Panel::Levels, Panel::FrequencyAnalysis, Panel::PhaseMeter];
    /// Every panel, in Window-menu order.
    pub const ALL: [Panel; 16] = [
        Panel::BatchProcess,
        Panel::Diagnostics,
        Panel::EffectsRack,
        Panel::EssentialSound,
        Panel::Favorites,
        Panel::Files,
        Panel::FrequencyAnalysis,
        Panel::History,
        Panel::Levels,
        Panel::Markers,
        Panel::MatchLoudness,
        Panel::MediaBrowser,
        Panel::Metadata,
        Panel::PhaseMeter,
        Panel::Playlist,
        Panel::Properties,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Panel::Files => "Files",
            Panel::Favorites => "Favorites",
            Panel::MediaBrowser => "Media Browser",
            Panel::EffectsRack => "Effects Rack",
            Panel::Markers => "Markers",
            Panel::Properties => "Properties",
            Panel::History => "History",
            Panel::MatchLoudness => "Match Loudness",
            Panel::Levels => "Levels",
            Panel::FrequencyAnalysis => "Frequency Analysis",
            Panel::PhaseMeter => "Phase Meter",
            Panel::Diagnostics => "Diagnostics",
            Panel::BatchProcess => "Batch Process",
            Panel::Metadata => "Metadata",
            Panel::Playlist => "Playlist",
            Panel::EssentialSound => "Essential Sound",
        }
    }
}

#[derive(Clone, Debug)]
pub struct RackSlot {
    pub idx: usize,
    pub params: Params,
    pub on: bool,
}

pub const RACK_SLOTS: usize = 16;

/// Where a recording in progress will land.
pub struct RecTarget {
    pub doc_id: u64,
    pub range: (usize, usize),
    /// Punch In: seconds of pre-roll recorded before the selection starts.
    pub punch_lead: Option<f64>,
}

#[derive(Clone, Debug)]
pub enum LoadIntent {
    Open,
    Append(u64),
    Audition,
    /// Open the file and place it on a multitrack session track.
    MtInsert { session_id: u64, track: usize, at: usize },
    /// Load a source referenced by a session file.
    SessionSource { session_id: u64, source_id: u64 },
    /// Reopen an audio backup after a crash, as the file it backs up.
    Recover { original: Option<PathBuf>, name: String },
}

/// Which editor fills the centre of the window.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Waveform,
    Multitrack,
}

pub struct EffectDialog {
    pub idx: usize,
    pub params: Params,
    pub preset: String,
    pub previewing: bool,
    pub bypass: bool,
    pub rendered: Option<Params>,
    pub last_change: Instant,
    pub drag_handle: Option<usize>,
    pub dry: Option<Buffer>,
    pub wet: Option<Buffer>,
    pub error: Option<String>,
    /// Editing a slot of the Effects Rack rather than applying directly.
    pub rack_slot: Option<usize>,
    /// Editing a multitrack rack slot: (session id, track id or None for the
    /// master, slot id). Changes are heard live.
    pub track_fx: Option<(u64, Option<u64>, u64)>,
    /// A VST3 plug-in's controls (an editing instance of the plug-in).
    pub plugin: Option<crate::plugin::editor::PluginEditor>,
}

pub enum Dialog {
    Effect(EffectDialog),
    /// New Audio File; `then_record` starts recording into it on OK.
    NewFile { name: String, rate: u32, channels: usize, bits: Option<u32>, seconds: f32, then_record: bool },
    Export { settings: ExportSettings, path: Option<PathBuf>, selection: bool },
    Preferences(Box<crate::prefs_ui::PrefsDialog>),
    MixPaste { mode: usize, clip_db: f32, orig_db: f32 },
    Convert { rate: u32, channels: usize },
    Shortcuts(Box<crate::shortcuts::ShortcutEditor>),
    /// Clip > Stretch: new length as a percentage of the original.
    ClipStretch { percent: f32 },
    /// Clip > Match Clip Volume.
    MatchClipVolume { mode: usize, target: f32 },
    /// Multitrack > Tempo and Metronome.
    Tempo { bpm: f64, beats_per_bar: u32, metronome_db: f32 },
    PluginManager,
    About,
    /// A newer release is available.
    Update(crate::update::Release),
    Message { title: String, text: String },
    ConfirmClose { doc: usize },
    ConfirmQuit,
    /// Backups left after Audemo didn't close normally (and the crash report, if any).
    Recover { items: Vec<crate::autosave::Recovery>, crash: Option<PathBuf> },
    /// An effect that needs the whole selection in memory, on a long selection.
    ConfirmLargeEffect { idx: Option<usize>, params: Params, minutes: f64, gb: f64 },
    NewSession { name: String, rate: u32, tracks: usize, format: crate::session::MasterFormat },
    ConfirmCloseSession { session: usize },
    AmplitudeStats { title: String, rx: Option<Receiver<crate::dsp::analysis::AmplitudeStats>>, stats: Option<crate::dsp::analysis::AmplitudeStats> },
}

/// Effects that need the whole selection at once ask first above this.
pub const LARGE_EFFECT_MINUTES: f64 = 30.0;

pub enum JobKind {
    /// Replace `range` of a document with the result.
    Edit { doc_id: u64, range: (usize, usize), active: Vec<bool>, new_rate: Option<u32>, select: bool },
    /// Render an effect preview.
    Preview { params: Params },
    /// Open the result as a new file (e.g. a multitrack mixdown).
    NewDoc { name: String, rate: u32 },
    /// Open the result as several files of `per` channels each.
    NewDocs { names: Vec<String>, rate: u32, per: usize },
    /// Multitrack Bounce: a new file, placed on a new track at `at`.
    MtBounce { session_id: u64, at: usize, name: String },
    /// Rendered clip stretches: each clip's channels, one clip after another.
    MtStretch { session_id: u64, clips: Vec<(u64, usize)>, percent: f32, remixed: bool },
}

/// A file being written in the background.
pub struct SaveJob {
    pub rx: Receiver<Result<(), String>>,
    pub progress: export::Progress,
    pub doc_id: u64,
    pub path: PathBuf,
    pub settings: ExportSettings,
    pub selection: bool,
    /// What was saved, to tell whether the document changed meanwhile.
    pub version: u64,
    pub markers: Vec<Marker>,
    pub meta: export::Metadata,
    pub started: Instant,
}

/// What a background job hands back: plain channels, or chunked audio
/// (from effects that ran block by block).
pub enum JobOut {
    Chans(Vec<Vec<f32>>),
    Audio(Audio),
}

/// A file being opened in the background.
pub struct Load {
    pub path: PathBuf,
    pub intent: LoadIntent,
    pub rx: Receiver<Result<io::Decoded, String>>,
    pub progress: export::Progress,
    pub started: Instant,
}

pub struct Job {
    /// How far along it is, for jobs that can tell (and be cancelled).
    pub progress: Option<export::Progress>,
    pub rx: Receiver<Result<JobOut, String>>,
    pub kind: JobKind,
    pub label: String,
    pub started: Instant,
}

pub enum Action {
    New,
    Open,
    OpenPaths(Vec<PathBuf>),
    Save,
    SaveAs,
    Close(usize),
    ForceClose(usize),
    Quit,
    Undo,
    Redo,
    JumpHistory(usize),
    Cut,
    Copy,
    Paste,
    PasteNew,
    Delete,
    Crop,
    SelectAll,
    Deselect,
    OpenEffect(usize),
    ApplyEffect(usize, Params),
    ApplyFavorite(&'static str, &'static str),
    ApplyFade { fade_in: bool, len: usize, curve: f32, cosine: bool },
    ApplyGain(f32),
    CaptureNoise,
    /// Effects > Learn Sound Model (for the Sound Remover).
    LearnSoundModel,
    Convert(u32, usize),
    AddMarker,
    /// Edit > Marker > Add CD Track / Cartridge Timer marker.
    AddMarkerKind(MarkerKind),
    /// Show a panel (bring its tab forward).
    ShowPanel(Panel),
    MarkerCmd(crate::markers_ui::MarkerCmd),
    ZeroCross(crate::markers_ui::ZeroMode),
    PlayToggle,
    Stop,
    Record,
    ToStart,
    ToEnd,
    PrevMarker,
    NextMarker,
    ZoomIn,
    ZoomOut,
    ZoomFull,
    ZoomSel,
    AmpIn,
    AmpOut,
    SetCursor(usize),
    Status(String),
    CloseAll,
    SaveAll,
    SaveSelectionAs,
    CopyToNew,
    MixPaste { mode: usize, clip_db: f32, orig_db: f32 },
    RepeatLast,
    OpenAppend,
    OpenRecent(PathBuf),
    Preferences,
    PreferencesPage(crate::prefs_ui::Page),
    /// Play the selection (or from the cursor) with pre-roll and post-roll.
    PlayWithRoll,
    /// Punch In: record over the selection, hearing pre-roll and post-roll.
    PunchRecord,
    ApplyRack,
    Audition(PathBuf),
    Pause,
    /// Move the playhead by this many seconds (Rewind / Fast Forward).
    Nudge(f64),
    ClearHistory,
    AmplitudeStatistics,
    PluginManager,
    SetMode(Mode),
    NewSession,
    MtAddTrack,
    MtDeleteTrack,
    MtSplit,
    MtInsertFiles,
    /// Place an open file on the selected track at the cursor.
    MtInsertDoc(u64),
    /// Mix the session (true = time selection only) to a new file.
    MtMixdown(bool),
    MtCloseSession(usize),
    /// Open the file behind a clip in the Waveform editor.
    MtEditSource(u64),
    /// Files dropped on the window while in the Multitrack editor.
    MtDropFiles(Vec<PathBuf>),
    /// An open file dragged onto a track.
    MtInsertAt { session_id: u64, doc_id: u64, track: usize, at: usize },
    MtAddBus,
    /// Clip and track commands (Multitrack menu, clip context menu).
    MtClip(crate::mt_ui::ClipCmd),
    /// Heal a spectral region (None = the current spectral selection).
    SpectralHeal(Option<crate::dsp::spectral::SpecShape>),
}

pub const FAVORITES: &[(&str, &str, &str)] = &[
    ("Fade In", "fade_in", ""),
    ("Fade Out", "fade_out", ""),
    ("Normalize to -0.1 dB", "normalize", "Normalize to -0.1 dB"),
    ("Normalize to -3 dB", "normalize", "Normalize to -3 dB"),
    ("Hard Limit to -1 dB", "hard_limiter", "Limit to -1 dB"),
    ("Remove 50 Hz Hum", "dehummer", "50 Hz, 4 harmonics"),
    ("Remove 60 Hz Hum", "dehummer", "60 Hz, 6 harmonics"),
    ("Repair Clipping", "declipper", ""),
    ("Vocal Presence EQ", "parametric_eq", "Vocal Presence"),
    ("Remove Rumble", "parametric_eq", "Remove Rumble"),
    ("Broadcast Compression", "dynamics", "Broadcast"),
];

/// A row of the Files panel: a session or an open file, by id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FileKey {
    Session(u64),
    Doc(u64),
}

pub struct App {
    /// Files panel: selected rows, the row Shift-click extends from, and
    /// whether the panel has keyboard focus (it was clicked last).
    pub files_sel: std::collections::BTreeSet<FileKey>,
    pub files_anchor: Option<FileKey>,
    pub files_focus: bool,
    pub files_drawn: bool,
    /// Drag-selecting rows: (press position below the list's top, rows
    /// selected before the drag when adding to them with Cmd/Ctrl).
    pub files_sweep: Option<(f32, std::collections::BTreeSet<FileKey>)>,
    /// Files and sessions waiting to be closed, one at a time (each unsaved
    /// one asks first), and the file being saved before it closes.
    pub close_queue: std::collections::VecDeque<FileKey>,
    pub close_waiting: Option<u64>,
    pub docs: Vec<Document>,
    pub active: Option<usize>,
    next_id: u64,
    pub engine: Engine,
    pub effects: Arc<Vec<EffectDef>>,
    pub clipboard: Option<(Vec<Vec<f32>>, u32)>,
    pub noise_print: Option<NoiseProfile>,
    /// Example of a sound to remove (Sound Remover).
    pub sound_model: Option<NoiseProfile>,
    pub dialog: Option<Dialog>,
    pub job: Option<Job>,
    pub saving: Option<SaveJob>,
    /// Timed backups (Preferences > Auto Save).
    pub autosave: crate::autosave::AutoSave,
    /// A plug-in scan in progress.
    pub plugin_scan: Option<Arc<std::sync::Mutex<crate::plugin::ScanProgress>>>,
    /// Bumped whenever the effect list changes (plug-ins rescanned).
    pub effects_gen: u64,
    pub plugin_filter: String,
    pub loads: Vec<Load>,
    pub status: String,
    pub status_at: Instant,
    pub show_spectral: bool,
    pub show_left: bool,
    pub show_bottom: bool,
    pub show_meters: bool,
    pub tab_top: Panel,
    pub tab_mid: Panel,
    pub tab_bot: Panel,
    pub tab_meter: Panel,
    pub analysis: crate::analysis_ui::AnalysisState,
    pub diag: crate::tools_ui::DiagState,
    pub batch: crate::tools_ui::BatchState,
    pub prefs: Prefs,
    pub rack: Vec<RackSlot>,
    pub rack_mix: f32,
    pub rack_in_db: f32,
    pub rack_out_db: f32,
    /// Master power: transport playback is heard through the rack.
    pub rack_on: bool,
    pub live: Option<LiveRack>,
    /// Effects Rack "Process": false = selection only, true = entire file.
    pub rack_entire: bool,
    pub rack_version: u64,
    pub rack_changed: Instant,
    pub last_effect: Option<(usize, Params)>,
    pub rec_target: Option<RecTarget>,
    pub browser_dir: PathBuf,
    pub browser_entries: Option<(PathBuf, Vec<(PathBuf, bool, u64)>)>,
    pub browser_selected: Option<PathBuf>,
    /// (document id, position) of a paused playback.
    pub paused: Option<(u64, f64)>,
    pub free_cache: std::cell::Cell<Option<(Instant, Option<u64>)>>,
    #[cfg(any(target_os = "macos", audemo_check_menu))]
    pub native_menu: Option<crate::macmenu::NativeMenu>,
    pub tool: Tool,
    pub looping: bool,
    pub follow: bool,
    pub meter_db: [f32; 2],
    pub meter_hold: [(f32, Instant); 2],
    pub actions: Vec<Action>,
    pub hud_gain: f32,
    pub drag_anchor: Option<usize>,
    /// Dragging the playhead (or the ruler) during playback.
    pub scrubbing: bool,
    /// A scrub happened this frame (following waits while you scrub).
    pub scrub_seen: bool,
    /// `scrub_seen` from the frame before (what following checks).
    pub scrub_now: bool,
    /// The channel mask last sent to the engine.
    pub sent_mask: [bool; 8],
    /// Following the playhead is held after you move the view yourself
    /// during playback, until the playhead comes back into view (or
    /// playback restarts). `follow_last` is the view following left.
    pub follow_hold: bool,
    pub follow_last: Option<(u64, f64, f64)>,
    /// The same, for the recording head while recording.
    pub rec_hold: bool,
    pub rec_last: Option<(u64, f64, f64)>,
    pub hand_anchor: Option<(f32, f64, f64)>,
    /// Waveform fade handle drag: (fade in?, length, curve, cosine).
    pub fade_drag: Option<(bool, usize, f32, bool)>,
    pub play_origin: usize,
    pub allow_quit: bool,
    /// Spectral brush diameter in pixels.
    pub brush_px: f32,
    /// Spectral selection being drawn: (tool, points or rect corners, spectral lane rect).
    pub spec_drag: Option<(Tool, Vec<(f64, f32)>)>,
    pub mode: Mode,
    pub sessions: Vec<crate::session::Session>,
    pub active_session: Option<usize>,
    pub mt: crate::mt_ui::MtState,
    pub marks: crate::markers_ui::MarkerState,
    /// A range-marker export in progress (reports its result).
    pub marker_export: Option<Receiver<String>>,
    /// Keyboard shortcuts in use (defaults plus the user's changes).
    pub keymap: crate::shortcuts::Keymap,
    /// Bumped when the shortcuts change (the macOS menu shows them).
    pub keymap_gen: u64,
    /// View > Show Pitch Display (over the spectral display).
    pub show_pitch: bool,
    pub pitch: PitchState,
    /// View > CD Layout.
    pub cd: crate::cd::CdLayout,
    /// A Mackie Control surface (Preferences > Control Surface).
    pub surface: Option<crate::control_surface::Surface>,
    /// A check for updates in progress.
    pub update_check: Option<crate::update::Check>,
    /// An update being downloaded, or ready to install.
    pub updater: Option<crate::update::Install>,
}

/// The pitch display's track, worked out in the background.
#[derive(Default)]
pub struct PitchState {
    /// ((document id, version), track)
    pub ready: Option<((u64, u64), Arc<crate::dsp::pitch::PitchTrack>)>,
    pub rx: Option<Receiver<((u64, u64), crate::dsp::pitch::PitchTrack)>>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, open: Vec<PathBuf>) -> Self {
        crate::theme::apply(&cc.egui_ctx);
        let wake = cc.egui_ctx.clone();
        crate::plugin::init_main_thread(move || wake.request_repaint());
        let prefs = Prefs::load();
        let engine = Engine::new(prefs.audio_config());
        let browser_dir = prefs
            .browser_dir
            .clone()
            .filter(|d| d.is_dir())
            .or_else(crate::prefs::home_dir)
            .unwrap_or_else(|| PathBuf::from("/"));
        let mut app = App {
            docs: Vec::new(),
            active: None,
            next_id: 1,
            status: match &engine.error {
                Some(e) => format!("Audio output unavailable: {e}"),
                None => format!("Output: {} @ {} Hz", engine.device_name, engine.out_rate),
            },
            engine,
            effects: Arc::new(Self::all_effects()),
            clipboard: None,
            noise_print: None,
            sound_model: None,
            dialog: None,
            job: None,
            saving: None,
            autosave: crate::autosave::AutoSave::default(),
            plugin_scan: None,
            effects_gen: 0,
            plugin_filter: String::new(),
            loads: Vec::new(),
            status_at: Instant::now(),
            show_spectral: false,
            show_left: true,
            show_bottom: true,
            show_meters: true,
            tab_top: Panel::Files,
            tab_mid: Panel::EffectsRack,
            tab_bot: Panel::History,
            tab_meter: Panel::Levels,
            analysis: Default::default(),
            diag: Default::default(),
            batch: Default::default(),
            prefs,
            rack: Vec::new(),
            rack_mix: 100.0,
            rack_in_db: 0.0,
            rack_out_db: 0.0,
            rack_on: false,
            live: None,
            rack_entire: false,
            rack_version: 1,
            rack_changed: Instant::now(),
            last_effect: None,
            rec_target: None,
            browser_dir,
            browser_entries: None,
            browser_selected: None,
            paused: None,
            free_cache: std::cell::Cell::new(None),
            #[cfg(any(target_os = "macos", audemo_check_menu))]
            native_menu: None,
            tool: Tool::Selection,
            looping: false,
            follow: true,
            meter_db: [-120.0; 2],
            meter_hold: [(-120.0, Instant::now()); 2],
            actions: Vec::new(),
            hud_gain: 0.0,
            drag_anchor: None,
            scrubbing: false,
            scrub_seen: false,
            scrub_now: false,
            sent_mask: [true; 8],
            follow_hold: false,
            follow_last: None,
            rec_hold: false,
            rec_last: None,
            hand_anchor: None,
            fade_drag: None,
            play_origin: 0,
            allow_quit: false,
            brush_px: 24.0,
            spec_drag: None,
            mode: Mode::Waveform,
            sessions: Vec::new(),
            active_session: None,
            mt: Default::default(),
            marks: Default::default(),
            marker_export: None,
            keymap: crate::shortcuts::Keymap::new(&[]),
            keymap_gen: 0,
            show_pitch: false,
            pitch: Default::default(),
            cd: Default::default(),
            surface: None,
            update_check: None,
            updater: None,
            files_sel: Default::default(),
            files_anchor: None,
            files_focus: false,
            files_drawn: false,
            files_sweep: None,
            close_queue: Default::default(),
            close_waiting: None,
        };
        let opened_files = !open.is_empty();
        if opened_files {
            app.actions.push(Action::OpenPaths(open));
        }
        app.apply_runtime_prefs(&cc.egui_ctx);
        app.rebuild_keymap();
        app.apply_control_surface();
        crate::update::cleanup();
        let leftovers = crate::autosave::leftover_backups();
        if !leftovers.is_empty() {
            app.autosave.stale = leftovers.clone();
            app.dialog = Some(Dialog::Recover { items: leftovers, crash: crate::new_crash_report() });
        } else if let Some(p) = crate::new_crash_report() {
            app.dialog = Some(Dialog::Message {
                title: "Audemo closed unexpectedly".into(),
                text: format!("Audemo crashed last time it ran. A report was saved to:\n\n{}\n\nPlease send that file in with what you were doing at the time.", p.display()),
            });
        }
        if app.prefs.check_updates {
            app.check_for_updates(false);
        }
        app.follow = app.prefs.follow;
        app.rack_entire = app.prefs.rack_entire;
        if crate::plugin::needs_first_scan() || app.prefs.scan_at_startup {
            app.plugin_scan = Some(crate::plugin::start_scan(false));
        }
        if !opened_files && app.prefs.startup == crate::prefs::Startup::MostRecent {
            if let Some(p) = app.prefs.recent.iter().find(|p| p.is_file()).cloned() {
                app.actions.push(Action::OpenPaths(vec![p]));
            }
        }
        #[cfg(any(target_os = "macos", audemo_check_menu))]
        app.init_native_menu();
        app
    }

    /// Push settings that live outside `App` (palette, time format, mixing
    /// rules …) from the preferences. Called at start-up and after OK.
    pub fn apply_runtime_prefs(&mut self, ctx: &egui::Context) {
        let p = &self.prefs;
        crate::audio::set_budget(p.memory_mb as usize * (1 << 20));
        crate::audio::set_work_dir(p.temp_dir.clone());
        crate::theme::set_look(ctx, p);
        crate::dsp::util::set_time_style(time_style_for(p));
        crate::dsp::resample::set_quality(match p.src_quality {
            crate::prefs::SrcQuality::Low => 8,
            crate::prefs::SrcQuality::Medium => 16,
            crate::prefs::SrcQuality::High => 32,
        });
        crate::editor::set_spec_log(p.spec_log);
        crate::session::set_mix_prefs(p.pan_law == crate::prefs::PanLaw::EqualPower, p.auto_crossfade, p.crossfade_curve == crate::prefs::FadeCurve::EqualPower, p.clip_fade_ms);
        crate::export::set_write_encoder(p.write_encoder);
        UNDO_LEVELS.store(p.undo_levels as usize, std::sync::atomic::Ordering::Relaxed);
        // Fewer undo levels: let go of the oldest steps now.
        let keep = p.undo_levels as usize;
        for d in self.docs.iter_mut() {
            if d.undo.len() > keep {
                let excess = d.undo.len() - keep;
                d.undo.drain(..excess);
            }
        }
        // Mix settings changed: rebuild the live mix of a playing session.
        for s in self.sessions.iter_mut() {
            s.version += 1;
        }
    }

    /// OK in Preferences: keep the new settings and apply what changed.
    pub fn apply_prefs(&mut self, ctx: &egui::Context, mut new: Prefs, opened_with: &Prefs) {
        // Keep what changed elsewhere while the window was open (recent
        // files, the last Save As format, the Media Browser).
        new.recent = self.prefs.recent.clone();
        new.export = self.prefs.export;
        new.shortcuts = self.prefs.shortcuts.clone();
        new.browser_dir = self.prefs.browser_dir.clone();
        if new.browser_autoplay == opened_with.browser_autoplay {
            new.browser_autoplay = self.prefs.browser_autoplay;
        }
        let old = std::mem::replace(&mut self.prefs, new);
        self.prefs.save();
        self.apply_runtime_prefs(ctx);
        if old.follow != self.prefs.follow {
            self.follow = self.prefs.follow;
        }
        if (old.cs_kind, &old.cs_input, &old.cs_output) != (self.prefs.cs_kind, &self.prefs.cs_input, &self.prefs.cs_output) {
            self.apply_control_surface();
        }
        if old.rack_entire != self.prefs.rack_entire {
            self.rack_entire = self.prefs.rack_entire;
        }
        if old.autosave_minutes != self.prefs.autosave_minutes || old.autosave != self.prefs.autosave {
            self.autosave.reset();
        }
        let (a, b) = (old.audio_config(), self.prefs.audio_config());
        if a != b {
            if self.engine.is_recording() && (a.host != b.host || a.input != b.input || a.in_map != b.in_map) {
                self.stop_recording();
            }
            match self.engine.set_config(b) {
                Ok(()) => self.set_status(format!("Audio: {} via {} at {} Hz", self.engine.device_name, self.engine.host_name, self.engine.out_rate)),
                Err(e) => self.dialog = Some(Dialog::Message { title: "Audio hardware".into(), text: format!("{e}\n\nCheck Edit > Preferences > Audio Hardware.") }),
            }
        }
        if old.force_doc_rate && !self.prefs.force_doc_rate {
            self.engine.set_rate_override(None);
        }
    }

    /// With "force hardware to document sample rate", run the output at
    /// the rate of the file about to play.
    pub fn prepare_output_rate(&mut self, rate: u32) {
        if self.prefs.force_doc_rate && !self.engine.is_recording() {
            self.engine.set_rate_override(Some(rate));
        }
    }

    /// View span multiplier for one Zoom In / Zoom Out (Preferences > General).
    pub fn zoom_step(&self, zoom_in: bool) -> f64 {
        let k = (1.0 - self.prefs.zoom_factor as f64 / 100.0).clamp(0.1, 0.9);
        if zoom_in {
            k
        } else {
            1.0 / k
        }
    }

    /// Span multiplier per 40 units of mouse wheel (Preferences > General).
    pub fn wheel_base(&self) -> f64 {
        (1.0 - 0.3 * self.prefs.wheel_zoom as f64 / 100.0).clamp(0.5, 0.995)
    }

    /// Built-in effects followed by the enabled plug-ins.
    pub fn all_effects() -> Vec<EffectDef> {
        let mut v = effects::registry();
        v.extend(crate::plugin::effect_defs());
        v
    }

    fn poll_plugin_scan(&mut self) {
        let done = self.plugin_scan.as_ref().map(|p| p.lock().map(|p| p.finished).unwrap_or(true)).unwrap_or(false);
        if done {
            let found = self.plugin_scan.take().and_then(|p| p.lock().ok().map(|p| p.found)).unwrap_or(0);
            self.reload_plugins();
            let n = crate::plugin::snapshot().plugins.len();
            self.set_status(format!("Plug-in scan finished: {found} new or updated, {n} available."));
        }
    }

    /// Rebuild the effect list after plug-ins were scanned, enabled or
    /// disabled, keeping rack slots and the last effect pointing at the same
    /// effects (by id).
    pub fn reload_plugins(&mut self) {
        let old = self.effects.clone();
        let new = Self::all_effects();
        let remap = |i: usize| old.get(i).and_then(|e| new.iter().position(|n| n.id == e.id));
        self.rack.retain_mut(|s| match remap(s.idx) {
            Some(i) => {
                s.idx = i;
                true
            }
            None => false,
        });
        self.last_effect = self.last_effect.take().and_then(|(i, p)| remap(i).map(|i| (i, p)));
        if let Some(Dialog::Effect(d)) = &mut self.dialog {
            match remap(d.idx) {
                Some(i) => d.idx = i,
                None => self.dialog = None,
            }
        }
        self.effects = Arc::new(new);
        self.effects_gen += 1;
        self.rack_touched();
        // Plug-ins a session couldn't load may be available now.
        for s in self.sessions.iter_mut() {
            let sr = s.sample_rate;
            for t in s.tracks.iter_mut() {
                for f in t.fx.iter_mut() {
                    f.revive(sr);
                }
            }
            for f in s.master_fx.iter_mut() {
                f.revive(sr);
            }
        }
    }

    pub fn doc(&self) -> Option<&Document> {
        self.active.and_then(|i| self.docs.get(i))
    }

    pub fn doc_mut(&mut self) -> Option<&mut Document> {
        match self.active {
            Some(i) => self.docs.get_mut(i),
            None => None,
        }
    }

    /// Free space on the drive holding the active file (cached for 10 s).
    pub fn free_space(&self) -> Option<u64> {
        if let Some((at, v)) = self.free_cache.get() {
            if at.elapsed() < Duration::from_secs(10) {
                return v;
            }
        }
        let dir = self
            .doc()
            .and_then(|d| d.path.as_ref().and_then(|p| p.parent().map(|p| p.to_path_buf())))
            .or_else(crate::prefs::home_dir)?;
        let v = crate::prefs::disk_free(&dir);
        self.free_cache.set(Some((Instant::now(), v)));
        v
    }

    pub fn set_status(&mut self, s: impl Into<String>) {
        self.status = s.into();
        self.status_at = Instant::now();
    }

    pub fn busy(&self) -> bool {
        matches!(self.job, Some(Job { kind: JobKind::Edit { .. }, .. }))
    }

    /// A cue marker at the playhead, or (stopped, with a selection) a range
    /// marker over the selection, as M does in Audition.
    fn add_marker(&mut self, kind: MarkerKind) {
        let playing = self.engine.status().playing;
        let pos = self.display_pos() as usize;
        let marker_name = self.prefs.marker_name.clone();
        if let Some(d) = self.doc_mut() {
            let n = d.markers.len() + 1;
            let name = format!("{} {n:02}", marker_name.trim());
            let mut m = match d.sel_range().filter(|_| !playing) {
                Some((a, b)) => Marker::range(a, b - a, name),
                None => Marker::point(pos, name),
            };
            m.kind = kind;
            d.markers.push(m);
            d.markers.sort_by_key(|m| m.pos);
            d.dirty = true;
        }
    }

    /// A new, unsaved file holding `audio`.
    pub fn new_document_from(&mut self, name: String, audio: Vec<Vec<f32>>, sr: u32, origin: &str) {
        let id = self.new_id();
        let mut doc = Document::new(id, name, None, audio, sr, None, origin);
        doc.dirty = true;
        self.add_doc(doc);
    }

    pub(crate) fn add_doc(&mut self, doc: Document) {
        self.docs.push(doc);
        self.active = Some(self.docs.len() - 1);
    }

    pub(crate) fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Choose an editing tool; the spectral tools turn on the spectral display.
    pub fn set_tool(&mut self, t: Tool) {
        self.tool = t;
        if t.spectral() {
            self.show_spectral = true;
            if self.mode == Mode::Multitrack {
                self.mode = Mode::Waveform;
            }
        }
    }

    pub fn find_effect(&self, id: &str) -> Option<usize> {
        self.effects.iter().position(|e| e.id == id)
    }

    /// Playhead if this document is playing, otherwise its cursor.
    pub fn display_pos(&self) -> f64 {
        match self.doc() {
            Some(d) => {
                let st = self.engine.status();
                if st.playing && st.tag == d.id {
                    st.pos
                } else {
                    d.cursor as f64
                }
            }
            None => 0.0,
        }
    }

    // ---------------------------------------------------------------- frame

    pub fn frame(&mut self, ctx: &egui::Context) {
        #[cfg(any(target_os = "macos", audemo_check_menu))]
        self.poll_native_menu(ctx);
        crate::plugin::pump();
        self.poll_plugin_scan();
        self.poll_loads();
        self.poll_job();
        self.poll_save();
        self.autosave_tick();
        self.handle_dropped_files(ctx);
        self.handle_shortcuts(ctx);
        self.update_meters(ctx);
        self.sync_channel_mask();
        self.follow_playhead();
        self.track_recording();
        self.maybe_render_preview();
        self.sync_live_rack();
        self.sync_sessions();
        self.poll_analysis();
        self.poll_tools();
        self.poll_marker_export();
        self.poll_control_surface();
        self.poll_update_check();
        if !self.files_drawn {
            self.files_focus = false;
        }
        self.files_drawn = false;
        self.pump_close_queue();
    }

    /// Every row of the Files panel, in order: sessions, then files.
    pub fn file_keys(&self) -> Vec<FileKey> {
        self.sessions.iter().map(|s| FileKey::Session(s.id)).chain(self.docs.iter().map(|d| FileKey::Doc(d.id))).collect()
    }

    /// Close these files and sessions, asking about each unsaved one in turn.
    pub fn close_files(&mut self, keys: Vec<FileKey>) {
        self.close_queue = keys.into();
        self.close_waiting = None;
        self.pump_close_queue();
    }

    /// Close a file right away (no questions).
    fn force_close_doc(&mut self, i: usize) {
        if i < self.docs.len() {
            if self.engine.status().tag == self.docs[i].id {
                self.engine.stop();
            }
            let id = self.docs[i].id;
            self.docs.remove(i);
            self.files_sel.remove(&FileKey::Doc(id));
            self.active = if self.docs.is_empty() { None } else { Some(i.min(self.docs.len() - 1)) };
        }
    }

    /// Work through the close queue until something needs an answer.
    fn pump_close_queue(&mut self) {
        loop {
            if self.dialog.is_some() || self.saving.is_some() || !self.actions.is_empty() {
                return;
            }
            // A file being saved before closing: close it once it's saved;
            // if the save was cancelled or failed, stop closing.
            if let Some(id) = self.close_waiting.take() {
                match self.docs.iter().position(|d| d.id == id) {
                    Some(i) if !self.docs[i].dirty => self.force_close_doc(i),
                    Some(_) => {
                        self.close_queue.clear();
                        return;
                    }
                    None => {}
                }
                continue;
            }
            let Some(key) = self.close_queue.pop_front() else { return };
            match key {
                FileKey::Doc(id) => {
                    let Some(i) = self.docs.iter().position(|d| d.id == id) else { continue };
                    if self.docs[i].recording {
                        self.set_status("Stop recording before closing that file.");
                        self.close_queue.clear();
                        return;
                    }
                    if self.docs[i].dirty {
                        self.active = Some(i);
                        self.dialog = Some(Dialog::ConfirmClose { doc: i });
                        return;
                    }
                    self.force_close_doc(i);
                }
                FileKey::Session(id) => {
                    let Some(i) = self.sessions.iter().position(|s| s.id == id) else { continue };
                    let rec_session = self.mt.rec.as_ref().map(|r| r.session_id);
                    if self.engine.is_recording() && rec_session == Some(id) {
                        self.set_status("Stop recording before closing that session.");
                        self.close_queue.clear();
                        return;
                    }
                    if self.sessions[i].dirty {
                        self.dialog = Some(Dialog::ConfirmCloseSession { session: i });
                        return;
                    }
                    self.mt_close_session(i);
                    self.files_sel.remove(&FileKey::Session(id));
                }
            }
        }
    }

    /// Keep the target file's live length and view in step with the input.
    fn track_recording(&mut self) {
        self.engine.poll_recording();
        self.mt_punch_tick();
        if !self.engine.is_recording() {
            self.rec_hold = false;
            self.rec_last = None;
        }
        let Some(t) = &self.rec_target else { return };
        let Some((rate, _)) = self.engine.recording_format() else { return };
        if t.punch_lead.is_some() {
            // Punch In ends with its post-roll (or when playback is stopped).
            let st = self.engine.status();
            if !st.playing || st.tag != t.doc_id {
                self.stop_recording();
            }
            return;
        }
        let frames = self.engine.recorded_frames();
        let doc_id = t.doc_id;
        let start = t.range.0;
        let follow = self.follow;
        let (mut hold, mut last) = (self.rec_hold, self.rec_last);
        if let Some(d) = self.docs.iter_mut().find(|d| d.id == doc_id) {
            // Zoomed all the way out: the whole recording stays in view, the
            // start fixed and the end growing with the take.
            let old_max = d.max_span();
            let full = d.recording && d.view_start <= 1.0 && d.view_end >= old_max - (old_max * 0.002).max(1.0);
            d.recording = true;
            d.pending = (frames as f64 * d.sample_rate as f64 / rate as f64) as usize;
            let head = (start + d.pending) as f64;
            if full {
                d.view_start = 0.0;
                d.view_end = d.max_span();
                last = Some((d.id, d.view_start, d.view_end));
                hold = false;
            } else if let Some(v) = rec_follow(&mut hold, &mut last, d.id, (d.view_start, d.view_end), head, follow) {
                d.view_end = d.max_span().min(v.1).max(v.1 - v.0);
                d.view_start = (d.view_end - (v.1 - v.0)).max(0.0);
                last = Some((d.id, d.view_start, d.view_end));
            }
        }
        self.rec_hold = hold;
        self.rec_last = last;
    }

    pub fn finish_frame(&mut self, ctx: &egui::Context) {
        let actions = std::mem::take(&mut self.actions);
        for a in actions {
            self.perform(a, ctx);
        }
        let st = self.engine.status();
        if st.playing || self.job.is_some() || self.engine.is_recording() || !self.loads.is_empty() || self.meter_db.iter().any(|d| *d > -100.0) {
            ctx.request_repaint();
        } else if matches!(self.dialog, Some(Dialog::Effect(ref d)) if d.previewing) {
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            self.wait_for_save();
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            if !self.allow_quit && (self.docs.iter().any(|d| d.dirty) || self.sessions.iter().any(|s| s.dirty)) {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.dialog = Some(Dialog::ConfirmQuit);
            } else {
                // Closing normally: this run's backups aren't needed any more.
                self.clear_backups();
            }
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        if !dropped.is_empty() {
            self.actions.push(if self.mode == Mode::Multitrack { Action::MtDropFiles(dropped) } else { Action::OpenPaths(dropped) });
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        // The Keyboard Shortcuts window is listening for a new key.
        if matches!(&self.dialog, Some(Dialog::Shortcuts(e)) if e.capturing.is_some()) {
            return;
        }
        let typing = ctx.wants_keyboard_input();
        let modal = matches!(self.dialog, Some(ref d) if !matches!(d, Dialog::Effect(_)));
        let ids = ctx.input_mut(|i| self.keymap.pressed(i, typing));
        let acts: Vec<Action> = ids.iter().filter_map(|id| crate::shortcuts::action(id)).collect();
        for a in acts {
            // In an effect dialog, Space toggles the preview and Esc closes it
            // (rack slots are heard through normal playback, so Space plays).
            if let Some(Dialog::Effect(d)) = &mut self.dialog.as_mut().filter(|d| !matches!(d, Dialog::Effect(e) if e.rack_slot.is_some() || e.track_fx.is_some())) {
                match a {
                    Action::PlayToggle => {
                        d.previewing = !d.previewing;
                        if !d.previewing {
                            self.engine.stop();
                        }
                        d.rendered = None;
                        continue;
                    }
                    Action::Deselect => {
                        self.close_effect_dialog();
                        continue;
                    }
                    _ => {}
                }
            }
            if modal && !matches!(a, Action::Quit) {
                if matches!(a, Action::Deselect) {
                    self.dialog = None;
                }
                continue;
            }
            if let Action::Status(s) = &a {
                if s == "__toggle_spectral" {
                    self.show_spectral = !self.show_spectral;
                    continue;
                }
                if s == "__toggle_pitch" {
                    self.show_pitch = !self.show_pitch;
                    self.show_spectral |= self.show_pitch;
                    continue;
                }
                if s == "__mix_paste" {
                    self.dialog = Some(Dialog::MixPaste { mode: 1, clip_db: 0.0, orig_db: 0.0 });
                    continue;
                }
                if s == "__shortcuts" {
                    self.dialog = Some(Dialog::Shortcuts(Box::default()));
                    continue;
                }
            }
            self.actions.push(a);
        }
    }

    fn update_meters(&mut self, ctx: &egui::Context) {
        let dt = ctx.input(|i| i.stable_dt).min(0.1);
        let peaks = self.engine.take_peaks();
        for c in 0..2 {
            let db = crate::dsp::util::lin_to_db(peaks[c]).max(-120.0);
            let fall = self.meter_db[c] - 24.0 * dt;
            self.meter_db[c] = db.max(fall).max(-120.0);
            let (hold, at) = self.meter_hold[c];
            if db >= hold || at.elapsed() > Duration::from_millis(1500) {
                self.meter_hold[c] = (db.max(if at.elapsed() > Duration::from_millis(1500) { -120.0 } else { hold }), Instant::now());
            }
        }
    }

    /// "Play only enabled channels": silence the channels switched off for
    /// editing in the file being played.
    fn sync_channel_mask(&mut self) {
        let mut mask = [true; 8];
        if self.prefs.play_enabled_only {
            let tag = self.engine.status().tag;
            if let Some(d) = self.docs.iter().find(|d| d.id == tag) {
                for (m, on) in mask.iter_mut().zip(&d.active_ch) {
                    *m = *on;
                }
            }
        }
        if mask != self.sent_mask {
            self.engine.set_channel_mask(mask);
            self.sent_mask = mask;
        }
    }

    fn follow_playhead(&mut self) {
        let centered = self.prefs.autoscroll == crate::prefs::AutoScroll::Centered;
        let st = self.engine.status();
        self.scrub_now = std::mem::take(&mut self.scrub_seen);
        if !st.playing {
            self.follow_hold = false;
            self.follow_last = None;
        }
        if !self.follow || !st.playing {
            return;
        }
        if self.scrub_now {
            // The view stays put under the pointer while you scrub.
            self.follow_last = None;
            return;
        }
        let (mut hold, mut last) = (self.follow_hold, self.follow_last);
        if let Some(d) = self.doc_mut() {
            if st.tag != d.id {
                return;
            }
            if let Some(v) = follow_view(&mut hold, &mut last, d.id, (d.view_start, d.view_end), st.pos, centered) {
                d.view_start = v.0;
                d.view_end = v.1;
                d.clamp_view();
                last = Some((d.id, d.view_start, d.view_end));
            }
        }
        self.follow_hold = hold;
        self.follow_last = last;
    }

    // ---------------------------------------------------------------- loading

    fn poll_loads(&mut self) {
        let mut done = Vec::new();
        for (i, l) in self.loads.iter().enumerate() {
            if let Ok(res) = l.rx.try_recv() {
                done.push((i, res));
            }
        }
        for (i, res) in done.into_iter().rev() {
            let Load { path, intent, .. } = self.loads.remove(i);
            let dec = match res {
                Ok(d) => d,
                Err(e) => {
                    if e == io::CANCELLED {
                        self.set_status(format!("Stopped opening {}", path.display()));
                    } else if !matches!(intent, LoadIntent::Audition) {
                        self.dialog = Some(Dialog::Message { title: "Couldn't open file".into(), text: format!("{}\n\n{e}", path.display()) });
                    }
                    if let LoadIntent::SessionSource { session_id, source_id } = intent {
                        if let Some(s) = self.sessions.iter_mut().find(|s| s.id == session_id) {
                            if let Some(src) = s.sources.get(&source_id) {
                                self.mt.missing.push(format!("{} ({})", src.name, path.display()));
                            }
                        }
                    }
                    continue;
                }
            };
            let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "Untitled".into());
            match intent {
                LoadIntent::Open => {
                    let id = self.new_id();
                    let len = dec.audio.len();
                    let rate = dec.sample_rate;
                    let doc = Document::from_decoded(id, name.clone(), path.clone(), dec);
                    self.add_doc(doc);
                    self.prefs.add_recent(path.clone());
                    self.prefs.save();
                    self.set_status(format!("Opened {name} ({})", format_time(len as f64, rate)));
                }
                LoadIntent::Append(doc_id) => {
                    if let Some(d) = self.docs.iter_mut().find(|d| d.id == doc_id) {
                        let end = d.len();
                        if dec.sample_rate == d.sample_rate && (dec.audio.n_ch() == d.n_ch() || dec.audio.n_ch() == 1) {
                            // Same format: the files' chunks are shared, nothing is copied.
                            d.push_undo("Append");
                            let joined = d.audio.append(&dec.audio);
                            let added = joined.len() - end;
                            d.set_audio(joined);
                            d.sel = Some((end, end + added));
                            d.cursor = end;
                        } else {
                            let mut audio = dec.audio.to_vec();
                            if dec.sample_rate != d.sample_rate {
                                audio = resample_channels(&audio, d.sample_rate as f64 / dec.sample_rate as f64);
                            }
                            let audio = remap_channels(&audio, d.n_ch());
                            let active = vec![true; d.n_ch()];
                            apply_edit(d, "Append", (end, end), &active, audio, None, true);
                        }
                        self.set_status(format!("Appended {name}"));
                    }
                }
                LoadIntent::MtInsert { session_id, track, at } => {
                    let doc_id = self.open_or_find_doc(&path, dec);
                    self.mt_insert_doc(session_id, track, at, doc_id);
                }
                LoadIntent::SessionSource { session_id, source_id } => {
                    let doc_id = self.open_or_find_doc(&path, dec);
                    // Audio from a recovered session backup counts as unsaved,
                    // so saving the session copies it next to the session.
                    if path.parent().map(|d| d.to_string_lossy().contains(" session backup ")).unwrap_or(false) {
                        if let Some(d) = self.docs.iter_mut().find(|d| d.id == doc_id) {
                            d.dirty = true;
                        }
                    }
                    self.mt_link_source(session_id, source_id, doc_id);
                }
                LoadIntent::Recover { original, name } => {
                    let id = self.new_id();
                    let mut doc = Document::from_decoded(id, name.clone(), path.clone(), dec);
                    doc.path = original;
                    doc.name = name.clone();
                    doc.origin = "Recovered".into();
                    doc.dirty = true;
                    self.add_doc(doc);
                    self.set_status(format!("Recovered {name} from its backup: save it to keep it."));
                }
                LoadIntent::Audition => {
                    if self.browser_selected.as_deref() == Some(path.as_path()) {
                        let len = dec.audio.len() as f64;
                        self.engine.play(dec.audio, dec.sample_rate, 0.0, len, false, BROWSER_TAG);
                    }
                }
            }
        }
    }

    pub(crate) fn load_async(&mut self, p: PathBuf, intent: LoadIntent) {
        let (tx, rx) = channel();
        let path = p.clone();
        let progress = export::Progress::default();
        let pr = progress.clone();
        std::thread::spawn(move || {
            let _ = tx.send(io::load_with(&path, &pr));
        });
        if !matches!(intent, LoadIntent::Audition) {
            self.set_status(format!("Opening {}…", p.display()));
        }
        self.loads.push(Load { path: p, intent, rx, progress, started: Instant::now() });
    }

    fn open_paths(&mut self, paths: Vec<PathBuf>) {
        for p in paths {
            if crate::session::is_session_file(&p) {
                self.open_session(&p);
                continue;
            }
            if let Some(i) = self.docs.iter().position(|d| d.path.as_deref() == Some(p.as_path())) {
                self.active = Some(i);
                continue;
            }
            self.load_async(p, LoadIntent::Open);
        }
    }

    // ---------------------------------------------------------------- jobs

    pub(crate) fn spawn_job(&mut self, label: String, kind: JobKind, f: impl FnOnce() -> Result<Vec<Vec<f32>>, String> + Send + 'static) {
        self.spawn_job_out(label, kind, move || f().map(JobOut::Chans));
    }

    /// A job that reports progress (and can be cancelled through it).
    pub(crate) fn spawn_job_progress(&mut self, label: String, kind: JobKind, f: impl FnOnce(&export::Progress) -> Result<JobOut, String> + Send + 'static) {
        let progress = export::Progress::default();
        let pr = progress.clone();
        self.spawn_job_out(label, kind, move || f(&pr));
        if let Some(j) = &mut self.job {
            j.progress = Some(progress);
        }
    }

    /// Stop waiting for the job running now (its result is thrown away).
    pub fn cancel_job(&mut self) {
        if let Some(j) = self.job.take() {
            if let Some(p) = &j.progress {
                p.cancel();
            }
            self.set_status(format!("{} cancelled.", j.label));
        }
    }

    pub(crate) fn spawn_job_out(&mut self, label: String, kind: JobKind, f: impl FnOnce() -> Result<JobOut, String> + Send + 'static) {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
                .unwrap_or_else(|_| Err("The effect failed unexpectedly.".into()));
            let _ = tx.send(r);
        });
        self.job = Some(Job { rx, kind, label, started: Instant::now(), progress: None });
    }

    fn poll_job(&mut self) {
        let res = match &self.job {
            Some(j) => match j.rx.try_recv() {
                Ok(r) => r,
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(_) => Err("The background task stopped.".into()),
            },
            None => return,
        };
        let job = self.job.take().unwrap();
        // Only document edits take chunked audio as it is.
        let res = match (res, &job.kind) {
            (Ok(JobOut::Audio(au)), JobKind::Edit { doc_id, range, select, new_rate: None, .. }) => {
                let (doc_id, range, select) = (*doc_id, *range, *select);
                if let Some(doc) = self.docs.iter_mut().find(|d| d.id == doc_id) {
                    apply_edit_audio(doc, &job.label, range, &au, select);
                    self.set_status(format!("{} applied in {:.2} s", job.label, job.started.elapsed().as_secs_f32()));
                }
                return;
            }
            (Ok(JobOut::Audio(au)), _) => Ok(au.to_vec()),
            (Ok(JobOut::Chans(c)), _) => Ok(c),
            (Err(e), _) => Err(e),
        };
        match job.kind {
            JobKind::Preview { params } => {
                if let Some(Dialog::Effect(d)) = &mut self.dialog {
                    match res {
                        Ok(out) => {
                            let sr = self.docs.get(self.active.unwrap_or(0)).map(|d| d.sample_rate).unwrap_or(48000);
                            let len = out.first().map(|c| c.len()).unwrap_or(0) as f64;
                            let wet: Buffer = Arc::new(out);
                            d.wet = Some(wet.clone());
                            d.rendered = Some(params);
                            d.error = None;
                            if d.previewing {
                                let buf = if d.bypass { d.dry.clone().unwrap_or(wet) } else { wet };
                                if self.engine.is_playing_tag(PREVIEW_TAG) {
                                    self.engine.replace_buffer(buf, sr, 0.0, len);
                                } else {
                                    self.engine.play(buf, sr, 0.0, len, true, PREVIEW_TAG);
                                }
                            }
                        }
                        Err(e) => {
                            d.error = Some(e);
                            d.rendered = Some(params);
                        }
                    }
                }
            }
            JobKind::NewDocs { names, rate, per } => match res {
                Ok(out) => {
                    let mut it = out.into_iter();
                    for name in &names {
                        let chans: Vec<Vec<f32>> = it.by_ref().take(per.max(1)).collect();
                        if chans.is_empty() {
                            break;
                        }
                        let id = self.new_id();
                        let mut doc = Document::new(id, name.clone(), None, chans, rate, None, &job.label);
                        doc.dirty = true;
                        self.add_doc(doc);
                    }
                    self.mode = Mode::Waveform;
                    self.set_status(format!("{}: {} new files", job.label, names.len()));
                }
                Err(e) => self.dialog = Some(Dialog::Message { title: job.label.clone(), text: e }),
            },
            JobKind::MtBounce { session_id, at, name } => match res {
                Ok(out) => self.mt_finish_bounce(session_id, at, name, out),
                Err(e) => self.dialog = Some(Dialog::Message { title: job.label.clone(), text: e }),
            },
            JobKind::MtStretch { session_id, clips, percent, remixed } => match res {
                Ok(out) => self.mt_finish_stretch(session_id, clips, percent, remixed, out),
                Err(e) => self.dialog = Some(Dialog::Message { title: job.label.clone(), text: e }),
            },
            JobKind::NewDoc { name, rate } => match res {
                Ok(out) => {
                    let id = self.new_id();
                    let mut doc = Document::new(id, name.clone(), None, out, rate, None, "Mixdown");
                    doc.dirty = true;
                    self.add_doc(doc);
                    self.mode = Mode::Waveform;
                    self.set_status(format!("{name} created in {:.2} s", job.started.elapsed().as_secs_f32()));
                }
                Err(e) => self.dialog = Some(Dialog::Message { title: job.label.clone(), text: e }),
            },
            JobKind::Edit { doc_id, range, active, new_rate, select } => {
                let out = match res {
                    Ok(o) => o,
                    Err(e) => {
                        self.dialog = Some(Dialog::Message { title: job.label.clone(), text: e });
                        return;
                    }
                };
                let Some(di) = self.docs.iter().position(|d| d.id == doc_id) else { return };
                let doc = &mut self.docs[di];
                let elapsed = job.started.elapsed().as_secs_f32();
                apply_edit(doc, &job.label, range, &active, out, new_rate, select);
                self.set_status(format!("{} applied in {:.2} s", job.label, elapsed));
            }
        }
    }

    fn maybe_render_preview(&mut self) {
        if self.job.is_some() {
            return;
        }
        let Some(Dialog::Effect(d)) = &self.dialog else { return };
        if !d.previewing || d.rendered.as_ref() == Some(&d.params) || d.last_change.elapsed() < Duration::from_millis(220) {
            return;
        }
        let Some(doc) = self.doc() else { return };
        let def_idx = d.idx;
        let params = d.params.clone();
        let generator = self.effects[def_idx].generator;
        let spec = doc.spec_sel.clone().filter(|_| !generator && !self.effects[def_idx].changes_length);
        let (a, b) = match &spec {
            Some(shape) => {
                let (n, _) = crate::dsp::spectral::spec_size(doc.sample_rate);
                let (lo, hi) = shape.bounds();
                ((lo.max(0.0) as usize).saturating_sub(n), ((hi.max(0.0) as usize) + n).min(doc.len()))
            }
            None => doc.target_range(),
        };
        let b = b.min(a + doc.sample_rate as usize * 20);
        let input = doc.audio.slice(a, b);
        let sr = doc.sample_rate;
        let n_ch = doc.n_ch();
        let np = self.noise_print.clone();
        let sm = self.sound_model.clone();
        let effects = self.effects.clone();
        let dry: Buffer = Arc::new(input.clone());
        if let Some(Dialog::Effect(d)) = &mut self.dialog {
            d.dry = Some(dry);
        }
        let p2 = params.clone();
        self.spawn_job("Preview".into(), JobKind::Preview { params }, move || {
            let ctx = Ctx { sample_rate: sr, channels: n_ch, noise_print: np.as_ref(), sound_model: sm.as_ref() };
            let input = if generator { vec![Vec::new(); n_ch] } else { input };
            let mut out = effects[def_idx].run(&input, &ctx, &p2)?;
            if let Some(shape) = &spec {
                out = crate::dsp::spectral::blend(&input, &out, &shape.shifted(-(a as f64)), sr);
            }
            // Keep previews short for generators too.
            for c in out.iter_mut() {
                c.truncate(sr as usize * 20);
            }
            Ok(out)
        });
    }

    fn rack_inputs(&self) -> Option<(Vec<(usize, Params)>, (usize, usize), Vec<Vec<f32>>, u32, usize)> {
        let doc = self.doc()?;
        let slots = self.rack.iter().filter(|s| s.on).map(|s| (s.idx, s.params.clone())).collect();
        let (a, b) = if self.rack_entire { (0, doc.len()) } else { doc.target_range() };
        Some((slots, (a, b), Vec::new(), doc.sample_rate, doc.n_ch()))
    }

    fn rack_settings(&self) -> RackSettings {
        RackSettings {
            slots: self.rack.iter().filter(|s| s.on).map(|s| (s.idx, s.params.clone())).collect(),
            mix: self.rack_mix,
            in_db: self.rack_in_db,
            out_db: self.rack_out_db,
        }
    }

    /// The rendered stream for document `id`, when the rack is live for it.
    pub fn live_stream(&self, id: u64) -> Option<Arc<StreamBuf>> {
        self.live.as_ref().filter(|l| l.doc_id == id).map(|l| l.sb.clone())
    }

    /// Keep the real-time rack renderer in step with the power switch, the
    /// active file and the rack settings.
    fn sync_live_rack(&mut self) {
        let settings = self.rack_settings();
        let want = self.rack_on && !settings.slots.is_empty() && !self.engine.is_recording();
        let target = self.doc().filter(|d| d.len() > 0).map(|d| (d.id, d.audio.clone(), d.sample_rate, d.cursor));
        let st = self.engine.status();
        let Some((id, audio, sr, cursor)) = target.filter(|_| want) else {
            if self.live.take().is_some() && self.engine.has_stream() {
                self.engine.set_stream(None);
            }
            return;
        };
        let stale = match &self.live {
            Some(l) => l.doc_id != id || !l.audio.ptr_eq(&audio),
            None => true,
        };
        if stale {
            let pos = if st.playing && st.tag == id { st.pos as usize } else { cursor };
            let live = LiveRack::start(self.effects.clone(), audio, sr, self.noise_print.clone(), settings, id, pos);
            let sb = live.sb.clone();
            self.live = Some(live);
            if st.playing && st.tag == id {
                self.engine.set_stream(Some(sb));
            } else if self.engine.has_stream() {
                self.engine.set_stream(None);
            }
        } else if let Some(l) = &mut self.live {
            l.update(settings);
            if !(st.playing && st.tag == id) {
                // Pre-render from wherever playback will start.
                l.sb.set_pos(cursor as f64);
            }
        }
        if let Some(e) = self.live.as_ref().and_then(|l| l.take_error()) {
            self.rack_on = false;
            self.live = None;
            if self.engine.has_stream() {
                self.engine.set_stream(None);
            }
            self.set_status(format!("Effects Rack turned off: {e}"));
        }
    }

    pub fn rack_touched(&mut self) {
        self.rack_version += 1;
        self.rack_changed = Instant::now();
    }

    pub fn apply_rack(&mut self) {
        self.apply_rack_ex(false);
    }

    pub fn apply_rack_ex(&mut self, confirmed: bool) {
        if self.busy() {
            return;
        }
        let Some((slots, (a, b), _, sr, n_ch)) = self.rack_inputs() else {
            self.set_status("Open or create a file first.");
            return;
        };
        if slots.is_empty() {
            self.set_status("The Effects Rack has no enabled effects.");
            return;
        }
        if b <= a {
            self.set_status("The file is empty.");
            return;
        }
        let minutes = (b - a) as f64 / sr.max(1) as f64 / 60.0;
        if !confirmed && minutes > LARGE_EFFECT_MINUTES {
            let gb = (b - a) as f64 * n_ch as f64 * 4.0 * 2.0 / 1e9;
            self.dialog = Some(Dialog::ConfirmLargeEffect { idx: None, params: Params::default(), minutes, gb });
            return;
        }
        self.rack_on = false;
        self.engine.stop();
        if matches!(self.job, Some(Job { kind: JobKind::Preview { .. }, .. })) {
            self.job = None;
        }
        let doc = self.doc().unwrap();
        let input = doc.audio.slice(a, b);
        let (doc_id, active) = (doc.id, doc.active_ch.clone());
        let (effects, np) = (self.effects.clone(), self.noise_print.clone());
        let (mix, gi, go) = (self.rack_mix, self.rack_in_db, self.rack_out_db);
        self.spawn_job_progress("Effects Rack".into(), JobKind::Edit { doc_id, range: (a, b), active, new_rate: None, select: true }, move |pr| {
            run_rack_with(&effects, &slots, input, sr, n_ch, np.as_ref(), mix, gi, go, pr).map(JobOut::Chans)
        });
    }

    fn mix_paste(&mut self, mode: usize, clip_db: f32, orig_db: f32) {
        let Some((clip, rate)) = self.clipboard.clone() else {
            self.set_status("The clipboard is empty.");
            return;
        };
        self.engine.stop();
        let Some(d) = self.doc_mut() else { return };
        let mut audio = clip;
        if rate != d.sample_rate {
            audio = resample_channels(&audio, d.sample_rate as f64 / rate as f64);
        }
        let audio = remap_channels(&audio, d.n_ch());
        let cg = db_to_lin(clip_db);
        let og = db_to_lin(orig_db);
        let clen = audio[0].len();
        let at = d.sel_range().map(|s| s.0).unwrap_or(d.cursor).min(d.len());
        let all = vec![true; d.n_ch()];
        match mode {
            0 => {
                let out = audio.iter().map(|c| c.iter().map(|v| v * cg).collect()).collect();
                apply_edit(d, "Mix Paste (Insert)", (at, at), &all, out, None, true);
            }
            2 => {
                let end = (at + clen).min(d.len());
                let out = audio.iter().map(|c| c.iter().map(|v| v * cg).collect()).collect();
                apply_edit(d, "Mix Paste (Replace)", (at, end), &all, out, None, true);
            }
            _ => {
                let end = (at + clen).min(d.len());
                let existing = d.audio.slice(at, end);
                let out: Vec<Vec<f32>> = (0..d.n_ch())
                    .map(|c| {
                        (0..clen)
                            .map(|i| {
                                let o = existing[c].get(i).copied().unwrap_or(0.0) * og;
                                let w = audio[c][i] * cg;
                                if mode == 3 { o * w } else { o + w }
                            })
                            .collect()
                    })
                    .collect();
                let label = if mode == 3 { "Mix Paste (Modulate)" } else { "Mix Paste (Overlap)" };
                apply_edit(d, label, (at, end), &all, out, None, true);
            }
        }
    }

    pub fn close_effect_dialog(&mut self) {
        if self.engine.is_playing_tag(PREVIEW_TAG) || matches!(self.engine.status().tag, PREVIEW_TAG) {
            self.engine.stop();
        }
        if matches!(self.job, Some(Job { kind: JobKind::Preview { .. }, .. })) {
            self.job = None;
        }
        self.dialog = None;
    }

    /// Run an effect on the selection (or the whole file) in the background.
    pub fn run_effect(&mut self, idx: usize, params: Params) {
        self.run_effect_ex(idx, params, false);
    }

    /// `confirmed`: the user has already agreed to load a very long selection.
    pub fn run_effect_ex(&mut self, idx: usize, params: Params, confirmed: bool) {
        if self.busy() {
            return;
        }
        if matches!(self.job, Some(Job { kind: JobKind::Preview { .. }, .. })) {
            self.job = None;
        }
        let effects = self.effects.clone();
        let def = &effects[idx];
        let Some(doc) = self.doc() else {
            self.set_status("Open or create a file first.");
            return;
        };
        // With a spectral selection the effect only changes what's inside it.
        if doc.spec_sel.is_some() && (def.generator || def.changes_length) {
            self.set_status(format!("{} can't work inside a spectral selection. Press Esc to clear it, then make a time selection.", def.name));
            return;
        }
        let spec = doc.spec_sel.clone().filter(|s| !s.is_empty());
        let (a, b) = if let Some(shape) = &spec {
            let (n, _) = crate::dsp::spectral::spec_size(doc.sample_rate);
            let (lo, hi) = shape.bounds();
            ((lo.max(0.0) as usize).saturating_sub(n), ((hi.max(0.0) as usize) + n).min(doc.len()))
        } else if def.generator {
            doc.sel_range().unwrap_or((doc.cursor, doc.cursor))
        } else {
            doc.target_range()
        };
        if !def.generator && b <= a {
            self.set_status("The file is empty.");
            return;
        }
        if def.stereo_only && doc.n_ch() < 2 {
            self.dialog = Some(Dialog::Message {
                title: def.name.into(),
                text: format!("{} needs a stereo file. Use Edit > Convert Sample Type to make this file stereo first.", def.name),
            });
            return;
        }
        // Sample-by-sample effects, and effects with a streaming version
        // (on stereo files), run straight from the chunked audio a block at
        // a time: no copy of the selection is ever loaded.
        let simple = crate::dsp::blockwise::supports(def.id);
        if spec.is_none() && !def.generator && (simple || crate::dsp::blockwise::streams(def.id, &params, doc.n_ch())) {
            let (src, active, doc_id, id, sr) = (doc.audio.clone(), doc.active_ch.clone(), doc.id, def.id, doc.sample_rate);
            self.last_effect = Some((idx, params.clone()));
            let kind = JobKind::Edit { doc_id, range: (a, b), active: active.clone(), new_rate: None, select: true };
            self.spawn_job_progress(def.name.to_string(), kind, move |pr| {
                let out = if simple {
                    crate::dsp::blockwise::run_with(id, &params, &src, a, b, &active, pr)
                } else {
                    crate::dsp::blockwise::stream_with(id, &params, &src, a, b, &active, sr, pr)
                };
                out.map(JobOut::Audio)
            });
            return;
        }
        // Everything else loads the selection; check before loading hours of it.
        let minutes = (b - a) as f64 / doc.sample_rate.max(1) as f64 / 60.0;
        if !def.generator && !confirmed && minutes > LARGE_EFFECT_MINUTES {
            let gb = (b - a) as f64 * doc.n_ch() as f64 * 4.0 * 2.0 / 1e9;
            self.dialog = Some(Dialog::ConfirmLargeEffect { idx: Some(idx), params, minutes, gb });
            return;
        }
        let input = if def.generator { vec![Vec::new(); doc.n_ch()] } else { doc.audio.slice(a, b) };
        let sr = doc.sample_rate;
        let n_ch = doc.n_ch();
        let active = doc.active_ch.clone();
        let src = doc.audio.clone();
        let doc_id = doc.id;
        let doc_name = doc.name.clone();
        let np = self.noise_print.clone();
        let sm = self.sound_model.clone();
        let label = def.name.to_string();
        let effects2 = effects.clone();
        if !def.generator || def.params.iter().any(|p| p.key == "duration") {
            self.last_effect = Some((idx, params.clone()));
        }
        // The Frequency Band Splitter opens each band as a new file.
        if def.id == "band_splitter" {
            let cross = effects::drawn::band_crossovers(&params, sr);
            let stem = std::path::Path::new(&doc_name).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            let hz = |f: f32| if f >= 1000.0 { format!("{:.1} kHz", f / 1000.0) } else { format!("{f:.0} Hz") };
            let names: Vec<String> = (0..=cross.len())
                .map(|b| {
                    let lo = if b == 0 { "0 Hz".to_string() } else { hz(cross[b - 1]) };
                    let hi = if b == cross.len() { hz(sr as f32 / 2.0) } else { hz(cross[b]) };
                    format!("{stem} Band {} ({lo}–{hi})", b + 1)
                })
                .collect();
            self.spawn_job(label, JobKind::NewDocs { names, rate: sr, per: n_ch }, move || {
                let ctx = Ctx { sample_rate: sr, channels: n_ch, noise_print: None, sound_model: None };
                effects2[idx].run(&input, &ctx, &params)
            });
            return;
        }
        let select = spec.is_none();
        let act = active.clone();
        self.spawn_job_out(label, JobKind::Edit { doc_id, range: (a, b), active, new_rate: None, select }, move || {
            let ctx = Ctx { sample_rate: sr, channels: n_ch, noise_print: np.as_ref(), sound_model: sm.as_ref() };
            let out = effects2[idx].run(&input, &ctx, &params)?;
            let mut out = match spec {
                Some(shape) => crate::dsp::spectral::blend(&input, &out, &shape.shifted(-(a as f64)), sr),
                None => out,
            };
            // Same length (most effects): hand back chunked audio, built here
            // with the input already freed, so the selection is never held
            // three times over. Channels left out of the edit are put back.
            if out.len() == n_ch && out.iter().all(|c| c.len() == b - a) {
                drop(input);
                for (c, ch) in out.iter_mut().enumerate() {
                    if !act.get(c).copied().unwrap_or(true) {
                        *ch = Vec::new();
                        *ch = src.channel_range(c, a, b);
                    }
                }
                return Ok(JobOut::Audio(Audio::from_vec_owned(out)));
            }
            Ok(JobOut::Chans(out))
        });
    }

    /// Spot Healing / Auto Heal: rebuild a spectral region from its surroundings.
    fn spectral_heal(&mut self, shape: Option<crate::dsp::spectral::SpecShape>) {
        if self.busy() {
            return;
        }
        let Some(doc) = self.doc() else { return };
        let Some(shape) = shape.or_else(|| doc.spec_sel.clone()).filter(|s| !s.is_empty()) else {
            self.set_status("Make a spectral selection first (Marquee, Lasso or Brush tool), or use the Spot Healing Brush.");
            return;
        };
        let (n, _) = crate::dsp::spectral::spec_size(doc.sample_rate);
        let (lo, hi) = shape.bounds();
        let a = (lo.max(0.0) as usize).saturating_sub(2 * n);
        let b = ((hi.max(0.0) as usize) + 2 * n).min(doc.len());
        if b <= a {
            return;
        }
        let input = doc.audio.slice(a, b);
        let (sr, doc_id, active) = (doc.sample_rate, doc.id, doc.active_ch.clone());
        let rel = shape.shifted(-(a as f64));
        self.engine.stop();
        self.spawn_job("Spectral Heal".into(), JobKind::Edit { doc_id, range: (a, b), active, new_rate: None, select: false }, move || {
            Ok(crate::dsp::spectral::heal(&input, &rel, sr))
        });
    }

    // ---------------------------------------------------------------- playback

    pub fn play_toggle(&mut self) {
        self.follow_hold = false;
        let Some(doc) = self.doc() else { return };
        let st = self.engine.status();
        if st.playing && st.tag == doc.id {
            // Space leaves the cursor where playback stopped, so the next
            // Space carries on from there (the Stop button still returns
            // to where playback started).
            self.engine.stop();
            let pos = self.engine.status().pos.round().max(0.0) as usize;
            self.paused = None;
            // Preferences: "Return CTI to start position on stop".
            let pos = if self.prefs.return_to_start { self.play_origin } else { pos };
            if let Some(d) = self.doc_mut() {
                d.cursor = pos.min(d.len());
            }
            return;
        }
        let rate = doc.sample_rate;
        self.prepare_output_rate(rate);
        let Some(doc) = self.doc() else { return };
        let len = doc.len();
        if let Some((pid, pos)) = self.paused {
            if pid == doc.id {
                let (buf, sr, id) = (doc.audio.clone(), doc.sample_rate, doc.id);
                let end = doc.sel_range().filter(|(a, b)| pos >= *a as f64 && pos < *b as f64).map(|s| s.1).unwrap_or(len);
                let start = doc.sel_range().map(|s| s.0).filter(|&a| (a as f64) <= pos).unwrap_or(0);
                self.paused = None;
                let stream = self.live_stream(id);
                self.engine.play_ex(buf, stream, sr, start as f64, end as f64, self.looping, id);
                self.engine.seek(pos);
                return;
            }
        }
        let (mut start, mut end) = match doc.sel_range() {
            Some((a, b)) if doc.cursor >= a && doc.cursor < b => (doc.cursor, b),
            Some((a, b)) => (a, b),
            None => (doc.cursor, len),
        };
        if start >= end {
            start = 0;
            end = len;
        }
        // When looping a selection, wrap back to its start rather than the cursor.
        let loop_start = doc.sel_range().map(|s| s.0).filter(|&a| a <= start).unwrap_or(start);
        let (buf, sr, id) = (doc.audio.clone(), doc.sample_rate, doc.id);
        self.play_origin = start;
        let stream = self.live_stream(id);
        self.engine.play_ex(buf, stream, sr, loop_start as f64, end as f64, self.looping, id);
        if start != loop_start {
            self.engine.seek(start as f64);
        }
    }

    /// Play the selection (or from the cursor) with the pre-roll and
    /// post-roll set in Preferences > Playback and Recording.
    pub fn play_with_roll(&mut self) {
        let Some(doc) = self.doc() else { return };
        let (pre, post) = (self.prefs.preroll_s as f64, self.prefs.postroll_s as f64);
        let sr = doc.sample_rate as f64;
        let len = doc.len() as f64;
        let (a, b) = doc.sel_range().map(|(a, b)| (a as f64, b as f64)).unwrap_or((doc.cursor as f64, len));
        let start = (a - pre * sr).max(0.0);
        let end = (b + post * sr).min(len);
        if end <= start {
            return;
        }
        let (buf, rate, id) = (doc.audio.clone(), doc.sample_rate, doc.id);
        self.prepare_output_rate(rate);
        self.paused = None;
        self.play_origin = a as usize;
        let stream = self.live_stream(id);
        self.engine.play_ex(buf, stream, rate, start, end, false, id);
    }

    pub fn restart_from_cursor_if_playing(&mut self) {
        self.follow_hold = false;
        let Some(doc) = self.doc() else { return };
        let st = self.engine.status();
        if st.playing && st.tag == doc.id {
            self.engine.stop();
            self.play_toggle();
        }
    }

    pub fn stop_recording(&mut self) {
        let target = self.rec_target.take();
        let Some((rec, rate)) = self.engine.stop_recording() else { return };
        for d in self.docs.iter_mut() {
            d.recording = false;
            d.pending = 0;
        }
        let Some(t) = target else { return };
        let Some(doc) = self.docs.iter_mut().find(|d| d.id == t.doc_id) else {
            self.set_status("The file being recorded into was closed; the recording was discarded.");
            return;
        };
        if rec.is_empty() {
            self.set_status("Recording was empty.");
            return;
        }
        let mut rec = rec;
        let mut range = t.range;
        if let Some(lead) = t.punch_lead {
            // Keep the part recorded over the selection (less the input
            // latency set in Preferences); outside it the file is unchanged.
            let offset = ((lead + self.prefs.rec_offset_ms as f64 / 1000.0) * rate as f64).round() as usize;
            let want = ((range.1 - range.0) as f64 * rate as f64 / doc.sample_rate as f64).round() as usize;
            let got = rec.len().saturating_sub(offset).min(want);
            if got == 0 {
                self.set_status("Punch In stopped before the selection: nothing was replaced.");
                return;
            }
            rec = rec.crop(offset, offset + got);
            if got < want {
                range.1 = range.0 + (got as f64 * doc.sample_rate as f64 / rate as f64).round() as usize;
            }
        }
        let secs = rec.len() as f64 / rate as f64;
        let label = if t.punch_lead.is_some() { "Punch In" } else { "Record" };
        let fits = t.punch_lead.is_none() || rec.len() == range.1 - range.0;
        if rate == doc.sample_rate && (rec.n_ch() == doc.n_ch() || rec.n_ch() == 1) && fits {
            // The take's chunks go straight into the file: nothing is copied.
            apply_edit_audio(doc, label, range, &rec, true);
        } else {
            let mut audio = rec.to_vec();
            if rate != doc.sample_rate {
                audio = resample_channels(&audio, doc.sample_rate as f64 / rate as f64);
            }
            let mut audio = remap_channels(&audio, doc.n_ch());
            let active = vec![true; doc.n_ch()];
            if t.punch_lead.is_some() {
                // Exactly the selection's length, so nothing after it moves.
                for c in audio.iter_mut() {
                    c.resize(range.1 - range.0, 0.0);
                }
            }
            apply_edit(doc, label, range, &active, audio, None, true);
        }
        doc.clamp_view();
        self.set_status(format!("Recorded {secs:.1} s"));
    }

    /// Punch In (waveform editor): play from the pre-roll before the
    /// selection to the post-roll after it, recording all the while, then
    /// replace just the selection with what was recorded over it.
    fn punch_record(&mut self) {
        if self.engine.is_recording() {
            self.stop_recording();
            return;
        }
        let Some(doc) = self.doc() else { return self.set_status("Open a file and select the part to record over.") };
        let Some((a, b)) = doc.sel_range() else { return self.set_status("Select the part to record over, then Punch In.") };
        let (id, sr, len, buf) = (doc.id, doc.sample_rate, doc.len(), doc.audio.clone());
        let pre = self.prefs.preroll_s as f64 * sr as f64;
        let post = self.prefs.postroll_s as f64 * sr as f64;
        let start = (a as f64 - pre).max(0.0);
        let end = (b as f64 + post).min(len as f64);
        self.engine.stop();
        if let Err(e) = self.engine.start_recording(Some(sr)) {
            self.dialog = Some(Dialog::Message { title: "Can't record".into(), text: e });
            return;
        }
        // The input starts now; so does playback from `start`.
        self.prepare_output_rate(sr);
        self.paused = None;
        self.play_origin = a;
        self.engine.play_ex(buf, None, sr, start, end, false, id);
        self.rec_target = Some(RecTarget { doc_id: id, range: (a, b), punch_lead: Some((a as f64 - start) / sr as f64) });
        self.set_status(format!("Punch In: recording over {} (pre-roll {:.1} s, post-roll {:.1} s). Space stops.", format_time((b - a) as f64, sr), self.prefs.preroll_s, self.prefs.postroll_s));
    }

    fn toggle_record(&mut self) {
        if self.engine.is_recording() {
            self.stop_recording();
            return;
        }
        // Like Audition, recording needs a file: ask for its format first.
        if self.doc().is_none() {
            let name = format!("Untitled {}", self.docs.len() + 1);
            self.dialog = Some(Dialog::NewFile { name, rate: 48000, channels: 2, bits: None, seconds: 0.0, then_record: true });
            return;
        }
        self.engine.stop();
        let want = self.doc().map(|d| d.sample_rate);
        let (rate, channels) = match self.engine.start_recording(want) {
            Ok(f) => f,
            Err(e) => {
                self.dialog = Some(Dialog::Message {
                    title: "Can't record".into(),
                    text: format!(
                        "{e}\n\nCheck the input device in Edit > Preferences > Audio Hardware. On macOS, allow microphone access for Audemo in System Settings > Privacy & Security > Microphone."
                    ),
                });
                return;
            }
        };
        let _ = channels;
        let d = self.doc_mut().unwrap();
        let range = d.sel_range().unwrap_or((d.cursor, d.cursor));
        d.sel = None;
        d.recording = true;
        d.pending = 0;
        self.rec_target = Some(RecTarget { doc_id: d.id, range, punch_lead: None });
        self.set_status(format!("Recording at {rate} Hz. Press Stop, Space or Shift+Space to finish."));
    }

    // ---------------------------------------------------------------- saving

    fn save(&mut self, force_dialog: bool) {
        let Some(doc) = self.doc() else { return };
        match (force_dialog, doc.direct_save(), doc.path.clone()) {
            (false, Some(mut settings), Some(path)) => {
                if doc.export.is_none() {
                    settings.dither = self.prefs.dither;
                    settings.include_meta = self.prefs.save_meta;
                }
                self.begin_save(path, settings, false)
            }
            _ => self.open_save_dialog(false),
        }
    }

    pub fn open_save_dialog(&mut self, selection: bool) {
        let Some(doc) = self.doc() else { return };
        // A file's own format first; otherwise the format used last time.
        let own = doc.export.is_some() || doc.path.as_deref().and_then(Container::from_path).is_some();
        let mut settings = match self.prefs.export {
            Some(last) if !own => last,
            _ => doc.save_as_settings(),
        };
        if doc.export.is_none() && (own || self.prefs.export.is_none()) {
            settings.dither = self.prefs.dither;
            settings.include_meta = self.prefs.save_meta;
        }
        self.dialog = Some(Dialog::Export { settings, path: None, selection });
    }

    /// The audio, markers and tags to write for the active document.
    fn save_payload(doc: &Document, selection: bool) -> (Audio, Vec<Marker>) {
        if selection {
            let (a, b) = doc.target_range();
            let markers = doc.markers.iter().filter_map(|m| m.within(a, b)).collect();
            (doc.audio.crop(a, b), markers)
        } else {
            (doc.audio.clone(), doc.markers.clone())
        }
    }

    /// Write the active file (or its selection) in the background.
    pub fn begin_save(&mut self, path: PathBuf, settings: ExportSettings, selection: bool) {
        if self.saving.is_some() {
            self.set_status("Wait for the current save to finish.");
            return;
        }
        let Some(doc) = self.doc() else { return };
        let (audio, mut markers) = Self::save_payload(doc, selection);
        if selection && !self.prefs.copy_markers {
            markers.clear();
        }
        let (meta, rate) = (doc.meta.clone(), doc.sample_rate);
        let progress = export::Progress::default();
        let (tx, rx) = channel();
        let (p2, path2) = (progress.clone(), path.clone());
        std::thread::spawn(move || {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| export::save_audio(&path2, &audio, rate, &settings, &meta, &markers, &p2)))
                .unwrap_or_else(|_| Err("The encoder failed unexpectedly.".into()));
            let _ = tx.send(r);
        });
        self.saving = Some(SaveJob {
            rx,
            progress,
            doc_id: doc.id,
            path,
            settings,
            selection,
            version: doc.version,
            markers: doc.markers.clone(),
            meta: doc.meta.clone(),
            started: Instant::now(),
        });
    }

    fn poll_save(&mut self) {
        let res = match &self.saving {
            Some(j) => match j.rx.try_recv() {
                Ok(r) => r,
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(_) => Err("The save stopped unexpectedly.".into()),
            },
            None => return,
        };
        let job = self.saving.take().unwrap();
        self.finish_save(job, res);
    }

    /// Block until a background save finishes (used before quitting).
    pub fn wait_for_save(&mut self) {
        if let Some(job) = self.saving.take() {
            let res = job.rx.recv().unwrap_or_else(|_| Err("The save stopped unexpectedly.".into()));
            self.finish_save(job, res);
        }
    }

    fn finish_save(&mut self, job: SaveJob, res: Result<(), String>) {
        let name = job.path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        match res {
            Ok(()) => {
                self.prefs.add_recent(job.path.clone());
                self.prefs.save();
                if job.selection {
                    self.set_status(format!("Saved selection as {name} ({})", job.settings.summary()));
                    return;
                }
                if let Some(d) = self.docs.iter_mut().find(|d| d.id == job.doc_id) {
                    let unchanged = d.version == job.version && d.markers == job.markers && d.meta == job.meta;
                    d.path = Some(job.path.clone());
                    d.name = name.clone();
                    d.export = Some(job.settings);
                    if matches!(job.settings.container, Container::Wav | Container::Flac) {
                        d.source_bits = job.settings.bits();
                    }
                    if unchanged {
                        d.dirty = false;
                    }
                }
                self.set_status(format!("Saved {name} ({})", job.settings.summary()));
            }
            Err(e) if e == "Cancelled" => self.set_status("Save cancelled."),
            Err(e) => self.dialog = Some(Dialog::Message { title: "Save failed".into(), text: e }),
        }
    }

    /// Save document `i` now, on this thread. Returns false if it wasn't saved.
    fn save_doc_now(&mut self, i: usize, path: PathBuf, settings: ExportSettings) -> bool {
        let d = &self.docs[i];
        let (audio, markers) = Self::save_payload(d, false);
        let res = export::save_audio(&path, &audio, d.sample_rate, &settings, &d.meta, &markers, &export::Progress::default());
        let job = SaveJob {
            rx: channel().1,
            progress: export::Progress::default(),
            doc_id: d.id,
            path,
            settings,
            selection: false,
            version: d.version,
            markers: d.markers.clone(),
            meta: d.meta.clone(),
            started: Instant::now(),
        };
        let ok = res.is_ok();
        self.finish_save(job, res);
        ok
    }

    /// Save every unsaved session and file, asking for a name where one is
    /// needed. Returns true when nothing is left unsaved.
    pub fn save_everything(&mut self) -> bool {
        self.wait_for_save();
        let (prev_session, prev_doc) = (self.active_session, self.active);
        // Sessions first: saving one can also save the files it uses.
        for i in 0..self.sessions.len() {
            if self.sessions[i].dirty {
                self.active_session = Some(i);
                self.save_session(false);
            }
        }
        for i in 0..self.docs.len() {
            if !self.docs[i].dirty {
                continue;
            }
            self.active = Some(i);
            let d = &self.docs[i];
            if let (Some(s), Some(p)) = (d.direct_save(), d.path.clone()) {
                self.save_doc_now(i, p, s);
            } else {
                let s = d.save_as_settings();
                if let Some(p) = self.pick_save_path(s.container) {
                    self.save_doc_now(i, p, s);
                }
            }
        }
        self.active_session = prev_session;
        self.active = prev_doc;
        !self.docs.iter().any(|d| d.dirty) && !self.sessions.iter().any(|s| s.dirty)
    }

    /// Ask where to save the active file in format `c`.
    pub fn pick_save_path(&self, c: Container) -> Option<PathBuf> {
        let doc = self.doc()?;
        let stem = Path::new(&doc.name).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "Untitled".into());
        let mut dlg = rfd::FileDialog::new().add_filter(c.label(), &[c.ext()]).set_file_name(format!("{stem}.{}", c.ext()));
        if let Some(dir) = doc.path.as_ref().and_then(|p| p.parent()) {
            dlg = dlg.set_directory(dir);
        }
        dlg.save_file().map(|p| if Container::from_path(&p) == Some(c) { p } else { p.with_extension(c.ext()) })
    }

    // ---------------------------------------------------------------- dispatcher

    pub fn perform(&mut self, action: Action, ctx: &egui::Context) {
        let action = action;
        // With the Files panel focused, Select All, Delete/Backspace and Esc
        // act on its rows.
        if self.files_focus {
            match action {
                Action::SelectAll => {
                    self.files_sel = self.file_keys().into_iter().collect();
                    return;
                }
                Action::Delete => {
                    let order = self.file_keys();
                    let keys: Vec<FileKey> = order.into_iter().filter(|k| self.files_sel.contains(k)).collect();
                    if !keys.is_empty() {
                        self.close_files(keys);
                    }
                    return;
                }
                Action::Deselect => {
                    self.files_sel.clear();
                    return;
                }
                _ => {}
            }
        }
        let editing = !matches!(
            action,
            Action::New
                | Action::Open
                | Action::OpenPaths(_)
                | Action::OpenRecent(_)
                | Action::Quit
                | Action::Status(_)
                | Action::Stop
                | Action::Close(_)
                | Action::ForceClose(_)
                | Action::Preferences
                | Action::PreferencesPage(_)
                | Action::Audition(_)
        );
        if editing && self.busy() {
            self.set_status("Please wait for the current effect to finish.");
            return;
        }
        let Some(action) = self.mt_perform(action, ctx) else { return };
        match action {
            Action::New => {
                let (rate, channels) = self.doc().map(|d| (d.sample_rate, d.n_ch())).unwrap_or((48000, 2));
                let name = format!("Untitled {}", self.docs.len() + 1);
                self.dialog = Some(Dialog::NewFile { name, rate, channels, bits: None, seconds: 0.0, then_record: false });
            }
            Action::Open => {
                let mut exts: Vec<&str> = io::OPEN_EXTENSIONS.to_vec();
                exts.push(crate::session::SESSION_EXT);
                exts.push(crate::session::OLD_SESSION_EXT);
                exts.push(crate::sesx::EXT);
                let picked = rfd::FileDialog::new()
                    .add_filter("Audio files and sessions", &exts)
                    .add_filter("All files", &["*"])
                    .pick_files();
                if let Some(p) = picked {
                    self.open_paths(p);
                }
            }
            Action::OpenPaths(p) => self.open_paths(p),
            Action::Save => self.save(false),
            Action::SaveAs => self.save(true),
            Action::Close(i) => {
                let i = if i == usize::MAX { match self.active { Some(a) => a, None => return } } else { i };
                if let Some(d) = self.docs.get(i) {
                    let id = d.id;
                    self.close_files(vec![FileKey::Doc(id)]);
                }
            }
            Action::ForceClose(i) => self.force_close_doc(i),
            Action::Quit => {
                self.wait_for_save();
                if (self.docs.iter().any(|d| d.dirty) || self.sessions.iter().any(|s| s.dirty)) && !self.allow_quit {
                    self.dialog = Some(Dialog::ConfirmQuit);
                } else {
                    self.allow_quit = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            Action::Undo => {
                self.engine.stop();
                if let Some(l) = self.doc_mut().and_then(|d| d.undo()) {
                    self.set_status(format!("Undo {l}"));
                }
            }
            Action::Redo => {
                self.engine.stop();
                if let Some(l) = self.doc_mut().and_then(|d| d.redo()) {
                    self.set_status(format!("Redo {l}"));
                }
            }
            Action::JumpHistory(target) => {
                self.engine.stop();
                if let Some(d) = self.doc_mut() {
                    while d.undo.len() > target {
                        if d.undo().is_none() {
                            break;
                        }
                    }
                    while d.undo.len() < target {
                        if d.redo().is_none() {
                            break;
                        }
                    }
                }
            }
            Action::Copy => {
                let res = self.doc().map(|d| d.sel_range().map(|(a, b)| (d.audio.slice(a, b), d.sample_rate, b - a)));
                match res {
                    Some(Some((clip, sr, n))) => {
                        self.clipboard = Some((clip, sr));
                        self.set_status(format!("Copied {}", format_time(n as f64, sr)));
                    }
                    Some(None) => self.set_status("Select something to copy."),
                    None => {}
                }
            }
            Action::Cut if self.doc().map(|d| d.spec_sel.is_some()).unwrap_or(false) => {
                self.set_status("Cut works on time selections. With a spectral selection, use Delete to silence it (or Esc to clear it).");
            }
            Action::Cut => {
                self.actions.push(Action::Copy);
                self.actions.push(Action::Delete);
            }
            Action::Delete if self.doc().map(|d| d.spec_sel.is_some()).unwrap_or(false) => {
                // Delete inside a spectral selection silences just that area.
                if let Some(idx) = self.find_effect("silence") {
                    self.engine.stop();
                    self.run_effect(idx, Params::default());
                }
            }
            Action::Delete => {
                self.engine.stop();
                let smooth_ms = if self.prefs.smooth_delete { self.prefs.smooth_delete_ms } else { 0.0 };
                if let Some(d) = self.doc_mut() {
                    if let Some((a, b)) = d.sel_range() {
                        let active = vec![true; d.n_ch()];
                        let n = (smooth_ms as f64 * d.sample_rate as f64 / 1000.0) as usize;
                        match smooth_join(&d.audio, a, b, n) {
                            // Crossfade across the join so it doesn't click. Markers
                            // move as for a plain delete of [a, b).
                            Some((range, xf)) => {
                                let markers: Vec<Marker> = d.markers.iter().filter_map(|m| m.after_edit(a, b - a, 0)).collect();
                                apply_edit(d, "Delete", range, &active, xf, None, false);
                                d.markers = markers;
                            }
                            None => apply_edit(d, "Delete", (a, b), &active, vec![Vec::new(); d.n_ch()], None, false),
                        }
                        d.cursor = a;
                    }
                }
            }
            Action::Crop => {
                self.engine.stop();
                if let Some(d) = self.doc_mut() {
                    if let Some((a, b)) = d.sel_range() {
                        d.push_undo("Crop");
                        // Shares the chunks inside the selection.
                        let audio = d.audio.crop(a, b);
                        d.markers = d.markers.iter().filter_map(|m| m.within(a, b)).collect();
                        d.set_audio(audio);
                        d.sel = None;
                        d.cursor = 0;
                        d.zoom_full();
                    }
                }
            }
            Action::Paste => {
                self.engine.stop();
                let smooth_ms = if self.prefs.smooth_edits { self.prefs.smooth_edits_ms } else { 0.0 };
                let Some((clip, rate)) = self.clipboard.clone() else {
                    self.set_status("The clipboard is empty.");
                    return;
                };
                if let Some(d) = self.doc_mut() {
                    let mut audio = clip;
                    if rate != d.sample_rate {
                        audio = resample_channels(&audio, d.sample_rate as f64 / rate as f64);
                    }
                    let mut audio = remap_channels(&audio, d.n_ch());
                    let range = d.sel_range().unwrap_or((d.cursor, d.cursor));
                    if smooth_ms > 0.0 {
                        let n = (smooth_ms as f64 * d.sample_rate as f64 / 1000.0) as usize;
                        smooth_insert(&d.audio, range, &mut audio, n);
                    }
                    let active = vec![true; d.n_ch()];
                    apply_edit(d, "Paste", range, &active, audio, None, true);
                } else {
                    self.actions.push(Action::PasteNew);
                }
            }
            Action::PasteNew => {
                let Some((clip, rate)) = self.clipboard.clone() else {
                    self.set_status("The clipboard is empty.");
                    return;
                };
                let id = self.new_id();
                let n = self.docs.len() + 1;
                let mut doc = Document::new(id, format!("Untitled {n}"), None, clip, rate, None, "Paste to New");
                doc.dirty = true;
                self.add_doc(doc);
            }
            Action::SelectAll => {
                if let Some(d) = self.doc_mut() {
                    let len = d.len();
                    d.sel = if len > 0 { Some((0, len)) } else { None };
                    d.spec_sel = None;
                }
            }
            Action::Deselect => {
                if let Some(d) = self.doc_mut() {
                    d.sel = None;
                    d.spec_sel = None;
                }
            }
            Action::SpectralHeal(shape) => self.spectral_heal(shape),
            Action::OpenEffect(idx) => {
                if self.doc().is_none() {
                    self.set_status("Open or create a file first.");
                    return;
                }
                self.close_effect_dialog();
                if self.effects[idx].params.is_empty() {
                    self.run_effect(idx, Params::default());
                    return;
                }
                let params = self.effects[idx].default_params();
                self.dialog = Some(Dialog::Effect(EffectDialog {
                    idx,
                    params,
                    preset: "(Default)".into(),
                    previewing: false,
                    bypass: false,
                    rendered: None,
                    last_change: Instant::now(),
                    drag_handle: None,
                    dry: None,
                    wet: None,
                    error: None,
                    rack_slot: None,
                    track_fx: None,
                    plugin: None,
                }));
            }
            Action::PluginManager => self.dialog = Some(Dialog::PluginManager),
            Action::ApplyEffect(idx, params) => {
                self.close_effect_dialog();
                self.run_effect(idx, params);
            }
            Action::ApplyFavorite(id, preset) => {
                if let Some(idx) = self.find_effect(id) {
                    let def = &self.effects[idx];
                    let params = if preset.is_empty() { def.default_params() } else { def.preset_params(preset).unwrap_or_else(|| def.default_params()) };
                    self.run_effect(idx, params);
                }
            }
            Action::ApplyFade { fade_in, len, curve, cosine } => {
                if let Some(d) = self.doc_mut() {
                    let total = d.len();
                    let len = len.min(total);
                    if len < 2 {
                        return;
                    }
                    let (a, b) = if fade_in { (0, len) } else { (total - len, total) };
                    let seg = d.audio.slice(a, b);
                    let out = effects::fade_shaped(&seg, fade_in, curve, cosine);
                    let active = d.active_ch.clone();
                    let (sel, cur) = (d.sel, d.cursor);
                    apply_edit(d, if fade_in { "Fade In" } else { "Fade Out" }, (a, b), &active, out, None, false);
                    d.sel = sel;
                    d.cursor = cur;
                }
            }
            Action::ApplyGain(db) => {
                if let Some(idx) = self.find_effect("amplify") {
                    let mut p = self.effects[idx].default_params();
                    p.set("left", crate::dsp::params::Value::F(db));
                    self.run_effect(idx, p);
                }
            }
            Action::CaptureNoise => {
                let Some(d) = self.doc() else { return };
                let Some((a, b)) = d.sel_range() else {
                    self.set_status("Select a noise-only region first, then capture the noise print (Shift+P).");
                    return;
                };
                match effects::capture_noise_print(&d.audio.slice(a, b), d.sample_rate) {
                    Ok(np) => {
                        let secs = (b - a) as f64 / d.sample_rate as f64;
                        self.noise_print = Some(np);
                        self.set_status(format!("Noise print captured ({secs:.2} s). Now select the audio to clean and run Noise Reduction."));
                    }
                    Err(e) => self.set_status(e),
                }
            }
            Action::LearnSoundModel => {
                let Some(d) = self.doc() else { return };
                let Some((a, b)) = d.sel_range() else {
                    self.set_status("Select a passage containing only the sound to remove, then Learn Sound Model.");
                    return;
                };
                match effects::capture_noise_print(&d.audio.slice(a, b), d.sample_rate) {
                    Ok(m) => {
                        let secs = (b - a) as f64 / d.sample_rate as f64;
                        self.sound_model = Some(m);
                        self.set_status(format!("Sound model learned from {secs:.2} s. Select the audio to clean and run Sound Remover."));
                    }
                    Err(_) => self.set_status("Select at least 0.1 s of the sound to learn it."),
                }
            }
            Action::Convert(rate, channels) => {
                let Some(d) = self.doc() else { return };
                let audio = d.audio.clone();
                let old = d.sample_rate;
                let len = d.len();
                let kind = JobKind::Edit { doc_id: d.id, range: (0, len), active: vec![true; d.n_ch()], new_rate: Some(rate), select: false };
                self.engine.stop();
                self.spawn_job("Convert Sample Type".into(), kind, move || {
                    let mut out = remap_channels(&audio.to_vec(), channels);
                    if rate != old {
                        out = resample_channels(&out, rate as f64 / old as f64);
                    }
                    Ok(out)
                });
            }
            Action::AddMarker => self.add_marker(MarkerKind::Cue),
            Action::AddMarkerKind(k) => self.add_marker(k),
            Action::MarkerCmd(c) => self.marker_cmd(c),
            Action::ShowPanel(p) => self.show_panel(p),
            Action::ZeroCross(z) => self.zero_cross(z),
            Action::PlayToggle if self.engine.is_recording() => self.stop_recording(),
            Action::Stop if self.engine.is_recording() => self.stop_recording(),
            Action::PlayToggle => self.play_toggle(),
            Action::Stop => {
                self.paused = None;
                self.engine.stop();
            }
            Action::Record => self.toggle_record(),
            Action::PunchRecord => {
                if self.mode == Mode::Multitrack {
                    self.mt_punch_record();
                } else {
                    self.punch_record();
                }
            }
            Action::ToStart => {
                if let Some(d) = self.doc_mut() {
                    d.cursor = 0;
                    let span = d.view_end - d.view_start;
                    d.view_start = 0.0;
                    d.view_end = span;
                    d.clamp_view();
                }
                self.restart_from_cursor_if_playing();
            }
            Action::ToEnd => {
                if let Some(d) = self.doc_mut() {
                    d.cursor = d.len();
                    let span = d.view_end - d.view_start;
                    d.view_end = d.max_span();
                    d.view_start = d.view_end - span;
                    d.clamp_view();
                }
                self.engine.stop();
            }
            Action::PrevMarker | Action::NextMarker => {
                let next = matches!(action, Action::NextMarker);
                let pos = self.display_pos() as usize;
                if let Some(d) = self.doc_mut() {
                    let mut stops: Vec<usize> = d.markers.iter().map(|m| m.pos).collect();
                    stops.push(0);
                    stops.push(d.len());
                    if let Some((a, b)) = d.sel_range() {
                        stops.push(a);
                        stops.push(b);
                    }
                    stops.sort_unstable();
                    stops.dedup();
                    let t = if next { stops.into_iter().find(|&p| p > pos) } else { stops.into_iter().rev().find(|&p| p < pos) };
                    if let Some(t) = t {
                        d.cursor = t;
                        if (t as f64) < d.view_start || (t as f64) > d.view_end {
                            let span = d.view_end - d.view_start;
                            d.view_start = t as f64 - span / 2.0;
                            d.view_end = d.view_start + span;
                            d.clamp_view();
                        }
                    }
                }
                self.restart_from_cursor_if_playing();
            }
            Action::ZoomIn | Action::ZoomOut => {
                let pos = self.display_pos();
                let f = self.zoom_step(matches!(action, Action::ZoomIn));
                if let Some(d) = self.doc_mut() {
                    let anchor = if pos >= d.view_start && pos <= d.view_end { pos } else { (d.view_start + d.view_end) / 2.0 };
                    d.zoom(f, anchor);
                }
            }
            Action::ZoomFull => {
                if let Some(d) = self.doc_mut() {
                    d.zoom_full();
                }
            }
            Action::ZoomSel => {
                if let Some(d) = self.doc_mut() {
                    if let Some((a, b)) = d.sel_range() {
                        d.zoom_to(a, b);
                    }
                }
            }
            Action::AmpIn => {
                if let Some(d) = self.doc_mut() {
                    d.amp_zoom = (d.amp_zoom * 1.5).min(64.0);
                }
            }
            Action::AmpOut => {
                if let Some(d) = self.doc_mut() {
                    d.amp_zoom = (d.amp_zoom / 1.5).max(1.0);
                }
            }
            Action::SetCursor(p) => {
                self.paused = None;
                if let Some(d) = self.doc_mut() {
                    d.cursor = p.min(d.len());
                }
                self.restart_from_cursor_if_playing();
            }
            Action::Status(s) if s.starts_with("__confirm_close:") => {
                let id: u64 = s["__confirm_close:".len()..].parse().unwrap_or(0);
                if let Some(i) = self.docs.iter().position(|d| d.id == id) {
                    self.dialog = Some(Dialog::ConfirmClose { doc: i });
                }
            }
            Action::Status(s) if s == "__show_rack" => self.show_panel(Panel::EffectsRack),
            Action::Status(s) if s.starts_with("__tool:") => {
                let t = match s[7..].parse::<u8>().unwrap_or(0) {
                    1 => Tool::Hand,
                    2 => Tool::Marquee,
                    3 => Tool::Lasso,
                    4 => Tool::Brush,
                    5 => Tool::SpotHeal,
                    _ => Tool::Selection,
                };
                self.set_tool(t);
            }
            Action::Status(s) => self.set_status(s),
            Action::CloseAll => {
                let keys = self.docs.iter().map(|d| FileKey::Doc(d.id)).collect();
                self.close_files(keys);
            }
            Action::SaveAll => {
                self.wait_for_save();
                let mut saved = 0;
                let mut skipped = 0;
                for i in 0..self.docs.len() {
                    let d = &self.docs[i];
                    if !d.dirty {
                        continue;
                    }
                    match (d.direct_save(), d.path.clone()) {
                        (Some(s), Some(p)) => {
                            if self.save_doc_now(i, p, s) {
                                saved += 1;
                            }
                        }
                        _ => skipped += 1,
                    }
                }
                self.set_status(if skipped > 0 {
                    format!("Saved {saved} file(s). {skipped} need Save As first (new files, or MP3/AAC not yet saved this session).")
                } else {
                    format!("Saved {saved} file(s).")
                });
            }
            Action::SaveSelectionAs => self.open_save_dialog(true),
            Action::CopyToNew => {
                let with_meta = self.prefs.copy_markers;
                let res = self.doc().map(|d| {
                    let (a, b) = d.target_range();
                    let markers: Vec<Marker> = if with_meta {
                        d.markers.iter().filter_map(|m| m.within(a, b)).collect()
                    } else {
                        Vec::new()
                    };
                    (d.audio.slice(a, b), d.sample_rate, markers, if with_meta { d.meta.clone() } else { Default::default() })
                });
                if let Some((audio, sr, markers, meta)) = res {
                    let id = self.new_id();
                    let n = self.docs.len() + 1;
                    let mut doc = Document::new(id, format!("Untitled {n}"), None, audio, sr, None, "Copy to New");
                    doc.markers = markers;
                    doc.meta = meta;
                    doc.dirty = true;
                    self.add_doc(doc);
                }
            }
            Action::MixPaste { mode, clip_db, orig_db } => self.mix_paste(mode, clip_db, orig_db),
            Action::RepeatLast => match self.last_effect.clone() {
                Some((idx, p)) => self.run_effect(idx, p),
                None => self.set_status("No effect has been applied yet."),
            },
            Action::OpenAppend => {
                let Some(doc_id) = self.doc().map(|d| d.id) else {
                    self.actions.push(Action::Open);
                    return;
                };
                if let Some(paths) = rfd::FileDialog::new().add_filter("Audio files", io::OPEN_EXTENSIONS).pick_files() {
                    for p in paths {
                        self.load_async(p, LoadIntent::Append(doc_id));
                    }
                }
            }
            Action::OpenRecent(p) => {
                if p.is_file() {
                    self.open_paths(vec![p]);
                } else {
                    self.prefs.recent.retain(|r| r != &p);
                    self.prefs.save();
                    self.dialog = Some(Dialog::Message { title: "File not found".into(), text: format!("{} no longer exists.", p.display()) });
                }
            }
            Action::Preferences => self.dialog = Some(crate::prefs_ui::dialog(&self.prefs, crate::prefs_ui::Page::General)),
            Action::PreferencesPage(page) => self.dialog = Some(crate::prefs_ui::dialog(&self.prefs, page)),
            Action::PlayWithRoll => self.play_with_roll(),
            Action::ApplyRack => self.apply_rack(),
            Action::Pause => {
                let st = self.engine.status();
                match (self.doc().map(|d| d.id), self.paused) {
                    (Some(id), Some((pid, _))) if pid == id => self.play_toggle(),
                    (Some(id), _) if st.playing && st.tag == id => {
                        self.paused = Some((id, st.pos));
                        self.engine.stop();
                    }
                    _ => {}
                }
            }
            Action::Nudge(secs) => {
                let st = self.engine.status();
                if let Some(d) = self.doc_mut() {
                    let delta = secs * d.sample_rate as f64;
                    if st.playing && st.tag == d.id {
                        self.engine.seek(st.pos + delta);
                    } else {
                        let len = d.len() as f64;
                        d.cursor = (d.cursor as f64 + delta).clamp(0.0, len) as usize;
                        if (d.cursor as f64) < d.view_start || (d.cursor as f64) > d.view_end {
                            let span = d.view_end - d.view_start;
                            d.view_start = d.cursor as f64 - span / 2.0;
                            d.view_end = d.view_start + span;
                            d.clamp_view();
                        }
                    }
                }
            }
            Action::AmplitudeStatistics => self.open_amplitude_stats(),
            Action::ClearHistory => {
                if let Some(d) = self.doc_mut() {
                    d.undo.clear();
                    d.redo.clear();
                }
                self.set_status("History cleared.");
            }
            // Handled by `mt_perform`.
            Action::SetMode(_)
            | Action::NewSession
            | Action::MtAddTrack
            | Action::MtDeleteTrack
            | Action::MtSplit
            | Action::MtInsertFiles
            | Action::MtInsertDoc(_)
            | Action::MtMixdown(_)
            | Action::MtCloseSession(_)
            | Action::MtEditSource(_)
            | Action::MtDropFiles(_)
            | Action::MtInsertAt { .. }
            | Action::MtAddBus
            | Action::MtClip(_) => {}
            Action::Audition(p) => {
                self.browser_selected = Some(p.clone());
                if self.engine.is_playing_tag(BROWSER_TAG) {
                    self.engine.stop();
                }
                if self.prefs.browser_autoplay {
                    self.load_async(p, LoadIntent::Audition);
                }
            }
        }
    }

    pub fn create_new(&mut self, name: &str, rate: u32, channels: usize, bits: Option<u32>, seconds: f32) {
        let id = self.new_id();
        let len = (seconds.max(0.0) as f64 * rate as f64) as usize;
        let name = if name.trim().is_empty() { format!("Untitled {}", self.docs.len() + 1) } else { name.trim().to_string() };
        let mut doc = Document::new(id, name, None, vec![vec![0.0; len]; channels.max(1)], rate, bits, "New Audio File");
        doc.dirty = true;
        self.add_doc(doc);
    }
}

/// Run an Effects Rack chain: input gain, each enabled effect in order,
/// dry/wet mix, output gain.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
pub fn run_rack(
    effects: &[EffectDef],
    slots: &[(usize, Params)],
    input: Vec<Vec<f32>>,
    sr: u32,
    n_ch: usize,
    np: Option<&NoiseProfile>,
    mix: f32,
    in_db: f32,
    out_db: f32,
) -> Result<Vec<Vec<f32>>, String> {
    run_rack_with(effects, slots, input, sr, n_ch, np, mix, in_db, out_db, &export::Progress::default())
}

/// `run_rack`, reporting progress effect by effect.
#[allow(clippy::too_many_arguments)]
pub fn run_rack_with(
    effects: &[EffectDef],
    slots: &[(usize, Params)],
    input: Vec<Vec<f32>>,
    sr: u32,
    n_ch: usize,
    np: Option<&NoiseProfile>,
    mix: f32,
    in_db: f32,
    out_db: f32,
    progress: &export::Progress,
) -> Result<Vec<Vec<f32>>, String> {
    let ctx = Ctx { sample_rate: sr, channels: n_ch, noise_print: np, sound_model: None };
    let gi = db_to_lin(in_db);
    let go = db_to_lin(out_db);
    let mut x: Vec<Vec<f32>> = input.iter().map(|c| c.iter().map(|s| s * gi).collect()).collect();
    for (k, (idx, p)) in slots.iter().enumerate() {
        if progress.cancelled() {
            return Err(crate::io::CANCELLED.into());
        }
        x = effects[*idx].run(&x, &ctx, p).map_err(|e| format!("{}: {e}", effects[*idx].name))?;
        progress.set((k + 1) as f32 / slots.len().max(1) as f32);
    }
    let m = (mix / 100.0).clamp(0.0, 1.0);
    let same = x.first().map(|c| c.len()) == input.first().map(|c| c.len());
    Ok(x.into_iter()
        .enumerate()
        .map(|(c, ch)| {
            ch.into_iter()
                .enumerate()
                .map(|(i, w)| {
                    if same {
                        (input[c.min(input.len() - 1)][i] * (1.0 - m) + w * m) * go
                    } else {
                        w * go
                    }
                })
                .collect()
        })
        .collect())
}

/// Replace `range` with `out`, record undo, keep markers and selection sane.
/// Deleting [a, b) with a crossfade of `n` frames across the join: the
/// range to replace and what replaces it. None if there isn't room.
pub fn smooth_join(audio: &Audio, a: usize, b: usize, n: usize) -> Option<((usize, usize), Vec<Vec<f32>>)> {
    let len = audio.len();
    let n = n.min(b - a).min(len - b);
    if n < 2 {
        return None;
    }
    let xf = (0..audio.n_ch())
        .map(|c| {
            let (x, y) = (audio.channel_range(c, a, a + n), audio.channel_range(c, b, b + n));
            (0..n)
                .map(|i| {
                    let t = (i as f32 + 0.5) / n as f32;
                    x[i] * (1.0 - t) + y[i] * t
                })
                .collect()
        })
        .collect();
    Some(((a, b + n), xf))
}

/// Blend the first and last `n` frames of `clip` (replacing [a, b)) with the
/// audio around it, so the paste doesn't click.
pub fn smooth_insert(audio: &Audio, (a, b): (usize, usize), clip: &mut [Vec<f32>], n: usize) {
    let len = audio.len();
    let clen = clip.first().map(|c| c.len()).unwrap_or(0);
    let n = n.min(clen / 2);
    if n < 2 {
        return;
    }
    for (c, ch) in clip.iter_mut().enumerate() {
        if c >= audio.n_ch() {
            continue;
        }
        // In: from what was playing at `a` into the clip.
        if a + n <= len {
            let src = audio.channel_range(c, a, a + n);
            for i in 0..n {
                let t = (i as f32 + 0.5) / n as f32;
                ch[i] = src[i] * (1.0 - t) + ch[i] * t;
            }
        }
        // Out: from the clip into what plays after `b`.
        if b >= n {
            let src = audio.channel_range(c, b - n, b);
            for i in 0..n {
                let t = (i as f32 + 0.5) / n as f32;
                let k = clen - n + i;
                ch[k] = ch[k] * (1.0 - t) + src[i] * t;
            }
        }
    }
}

pub fn apply_edit(
    doc: &mut Document,
    label: &str,
    range: (usize, usize),
    active: &[bool],
    out: Vec<Vec<f32>>,
    new_rate: Option<u32>,
    select: bool,
) {
    doc.push_undo(label);
    let (a, b) = (range.0.min(doc.len()), range.1.min(doc.len()));
    let out_len = out.first().map(|c| c.len()).unwrap_or(0);
    // A spectral selection only survives edits that keep every sample in place.
    if new_rate.is_some() || out_len != b - a {
        doc.spec_sel = None;
    }
    let whole = new_rate.is_some() || (out.len() != doc.n_ch() && a == 0 && b == doc.len());
    if whole {
        // Channel count or sample rate changed: replace everything.
        let ratio = new_rate.map(|r| r as f64 / doc.sample_rate as f64).unwrap_or(1.0);
        if let Some(r) = new_rate {
            doc.sample_rate = r;
            doc.source_bits = None;
        }
        doc.markers = doc.markers.iter().map(|m| m.scaled(ratio)).collect();
        doc.cursor = (doc.cursor as f64 * ratio) as usize;
        doc.sel = None;
        doc.set_audio(out);
        doc.active_ch = vec![true; doc.n_ch()];
        doc.zoom_full();
        return;
    }
    let same_len = out_len == b - a;
    // Only the chunks the edit touches are rebuilt; the rest are shared with
    // the undo step. Inactive channels (and, for a stereo result on a
    // surround file, the other channels) are left alone.
    let keep: Vec<bool> = (0..doc.n_ch()).map(|c| !active.get(c).copied().unwrap_or(true)).collect();
    let audio = doc.audio.replace(a, b, &out, &keep);
    // Same-length edits (effects, repairs) leave markers where they are;
    // inserts and deletes move the ones after the edit.
    if !same_len {
        doc.shift_markers(a, b - a, out_len);
    }
    doc.set_audio(audio);
    doc.sel = if select && out_len > 0 { Some((a, a + out_len)) } else { None };
    doc.cursor = a;
}

/// `apply_edit` with audio that's already chunked (a recording): its chunks
/// are shared, not copied.
pub fn apply_edit_audio(doc: &mut Document, label: &str, range: (usize, usize), audio: &Audio, select: bool) {
    doc.push_undo(label);
    let (a, b) = (range.0.min(doc.len()), range.1.min(doc.len()));
    let n = audio.len();
    if n != b - a {
        doc.spec_sel = None;
        doc.shift_markers(a, b - a, n);
    }
    let joined = doc.audio.replace_with(a, b, audio);
    doc.set_audio(joined);
    doc.sel = if select && n > 0 { Some((a, a + n)) } else { None };
    doc.cursor = a;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(len: usize) -> Document {
        let a: Vec<f32> = (0..len).map(|i| i as f32).collect();
        Document::new(1, "t.wav".into(), None, vec![a.clone(), a], 1000, Some(16), "Open")
    }

    #[test]
    fn delete_insert_undo_redo() {
        let mut d = doc(100);
        let all = vec![true, true];
        apply_edit(&mut d, "Delete", (10, 20), &all, vec![vec![], vec![]], None, false);
        assert_eq!(d.len(), 90);
        assert_eq!(d.audio.sample(0, 10), 20.0);
        apply_edit(&mut d, "Paste", (5, 5), &all, vec![vec![-1.0; 3], vec![-1.0; 3]], None, true);
        assert_eq!(d.len(), 93);
        assert_eq!(d.sel, Some((5, 8)));
        assert_eq!(d.undo.len(), 2);
        d.undo();
        assert_eq!(d.len(), 90);
        d.undo();
        assert_eq!(d.len(), 100);
        assert_eq!(d.audio.sample(0, 15), 15.0);
        d.redo();
        assert_eq!(d.len(), 90);
        assert_eq!(d.redo.len(), 1);
    }

    #[test]
    fn inactive_channel_untouched_for_same_length_edits() {
        let mut d = doc(50);
        apply_edit(&mut d, "Silence", (0, 50), &[true, false], vec![vec![0.0; 50], vec![0.0; 50]], None, true);
        assert_eq!(d.audio.sample(0, 30), 0.0);
        assert_eq!(d.audio.sample(1, 30), 30.0);
    }

    #[test]
    fn markers_follow_edits() {
        let mut d = doc(100);
        d.markers = vec![Marker::point(5, "a"), Marker::point(15, "b"), Marker::point(60, "c")];
        let all = vec![true, true];
        apply_edit(&mut d, "Delete", (10, 20), &all, vec![vec![], vec![]], None, false);
        let pos: Vec<usize> = d.markers.iter().map(|m| m.pos).collect();
        assert_eq!(pos, vec![5, 50]);
        d.undo();
        assert_eq!(d.markers.len(), 3);
    }

    #[test]
    fn convert_replaces_whole_file() {
        let mut d = doc(1000);
        let mono = remap_channels(&d.audio.to_vec(), 1);
        let out = resample_channels(&mono, 2.0);
        apply_edit(&mut d, "Convert Sample Type", (0, 1000), &[true, true], out, Some(2000), false);
        assert_eq!(d.n_ch(), 1);
        assert_eq!(d.sample_rate, 2000);
        assert_eq!(d.len(), 2000);
        assert_eq!(d.active_ch.len(), 1);
        d.undo();
        assert_eq!((d.n_ch(), d.sample_rate, d.len()), (2, 1000, 1000));
    }

    #[test]
    fn effects_keep_markers_inside_the_range() {
        let mut d = Document::new(1, "t".into(), None, vec![vec![0.1; 1000]], 1000, None, "t");
        d.markers.push(Marker::point(500, "m"));
        apply_edit(&mut d, "fx", (0, 1000), &[true], vec![vec![0.2; 1000]], None, false);
        assert_eq!(d.markers.len(), 1, "same-length edit keeps the marker");
        apply_edit(&mut d, "del", (100, 200), &[true], vec![Vec::new()], None, false);
        assert_eq!(d.markers[0].pos, 400, "a delete before it moves it back");
    }

    #[test]
    fn rack_chain_gain_and_mix() {
        let effects = crate::dsp::effects::registry();
        let amp = effects.iter().position(|e| e.id == "amplify").unwrap();
        let inv = effects.iter().position(|e| e.id == "invert").unwrap();
        let mut p = effects[amp].default_params();
        p.set("left", crate::dsp::params::Value::F(6.0206));
        let input = vec![vec![0.25f32; 100]];
        // +6 dB then invert, fully wet, -6 dB output: back to -0.25.
        let slots = vec![(amp, p.clone()), (inv, Params::default())];
        let out = run_rack(&effects, &slots, input.clone(), 1000, 1, None, 100.0, 0.0, -6.0206).unwrap();
        assert!((out[0][10] + 0.25).abs() < 1e-3, "{}", out[0][10]);
        // 50% mix of dry 0.25 and wet -0.25 cancels.
        let out = run_rack(&effects, &slots[1..], input, 1000, 1, None, 50.0, 0.0, 0.0).unwrap();
        assert!(out[0][10].abs() < 1e-6);
    }

    #[test]
    fn recording_extends_view_span() {
        let mut d = doc(0);
        d.recording = true;
        d.pending = 500;
        assert!(d.max_span() >= 30_000.0);
        d.recording = false;
        d.pending = 0;
        assert_eq!(d.max_span(), 64.0);
    }

    #[test]
    fn view_clamps_and_zooms() {
        let mut d = doc(10_000);
        d.zoom(0.1, 5000.0);
        assert!((d.view_end - d.view_start - 1000.0).abs() < 1.0);
        d.view_start = 9500.0;
        d.view_end = 10_500.0;
        d.clamp_view();
        assert!(d.view_end <= 10_000.0 + 1e-6);
        d.zoom(1e9, 0.0);
        assert_eq!((d.view_start, d.view_end), (0.0, 10_000.0));
    }
}

/// Auto-scroll for a playing view: returns the view to move to, if any.
/// `last` is the view this left last frame; if it has changed since, you
/// moved it, and following holds (`hold`) until the playhead is back in
/// view short of where following would move it (the middle when centred,
/// the right edge otherwise), so you can look elsewhere while it plays.
pub fn follow_view(hold: &mut bool, last: &mut Option<(u64, f64, f64)>, id: u64, view: (f64, f64), pos: f64, centered: bool) -> Option<(f64, f64)> {
    let (a, b) = view;
    let span = b - a;
    if let Some((lid, la, lb)) = *last {
        if lid == id && ((la - a).abs() > 0.5 || (lb - b).abs() > 0.5) {
            *hold = true;
        }
    }
    *last = Some((id, a, b));
    let resume_at = if centered { a + span / 2.0 } else { b };
    if *hold {
        if pos >= a && pos <= resume_at {
            *hold = false;
        } else {
            return None;
        }
    }
    if centered {
        // Keep the playhead in the middle once it gets there.
        if pos > a + span / 2.0 || pos < a {
            return Some((pos - span / 2.0, pos - span / 2.0 + span));
        }
    } else if pos > b || pos < a {
        return Some((pos - span * 0.02, pos - span * 0.02 + span));
    }
    None
}

#[cfg(test)]
mod follow_tests {
    use super::follow_view;

    #[test]
    fn following_holds_while_you_look_elsewhere() {
        let (mut hold, mut last) = (false, None);
        // Page mode: the playhead runs off the right edge and the view follows.
        assert_eq!(follow_view(&mut hold, &mut last, 1, (0.0, 100.0), 50.0, false), None);
        let v = follow_view(&mut hold, &mut last, 1, (0.0, 100.0), 101.0, false).unwrap();
        last = Some((1, v.0, v.1));
        // You scroll back to the start: following holds while the playhead is out of view.
        assert_eq!(follow_view(&mut hold, &mut last, 1, (0.0, 100.0), 150.0, false), None);
        assert!(hold);
        assert_eq!(follow_view(&mut hold, &mut last, 1, (0.0, 100.0), 300.0, false), None);
        // You scroll ahead of it: it resumes once the playhead enters the view.
        assert_eq!(follow_view(&mut hold, &mut last, 1, (400.0, 500.0), 350.0, false), None);
        assert!(hold);
        assert_eq!(follow_view(&mut hold, &mut last, 1, (400.0, 500.0), 410.0, false), None);
        assert!(!hold);
        assert!(follow_view(&mut hold, &mut last, 1, (400.0, 500.0), 501.0, false).is_some());
    }
}

/// Keeping the recording head in view: the view pages on as the head nears
/// its right edge. If you move the view yourself (`last` differs from what
/// this left), it stays where you put it until the head is back in view.
pub fn rec_follow(hold: &mut bool, last: &mut Option<(u64, f64, f64)>, id: u64, view: (f64, f64), head: f64, follow: bool) -> Option<(f64, f64)> {
    let (a, b) = view;
    let span = b - a;
    if let Some((lid, la, lb)) = *last {
        if lid == id && ((la - a).abs() > 0.5 || (lb - b).abs() > 0.5) {
            *hold = true;
        }
    }
    *last = Some((id, a, b));
    if *hold {
        // Back in view, including right at its edge: scrolling right during a
        // recording stops at the head, so that's where you catch up with it.
        if head >= a && head <= b + span * 0.02 {
            *hold = false;
        } else {
            return None;
        }
    }
    if follow && head > b - span * 0.05 {
        let end = head + span * 0.25;
        return Some((end - span, end));
    }
    None
}

#[cfg(test)]
mod rec_follow_tests {
    use super::rec_follow;

    #[test]
    fn scrolling_away_while_recording_stays_put() {
        let (mut hold, mut last) = (false, None);
        assert_eq!(rec_follow(&mut hold, &mut last, 1, (0.0, 100.0), 50.0, true), None);
        let v = rec_follow(&mut hold, &mut last, 1, (0.0, 100.0), 96.0, true).unwrap();
        last = Some((1, v.0, v.1));
        // You scroll back to the start while it records on.
        assert_eq!(rec_follow(&mut hold, &mut last, 1, (0.0, 100.0), 130.0, true), None);
        assert!(hold);
        assert_eq!(rec_follow(&mut hold, &mut last, 1, (0.0, 100.0), 400.0, true), None);
        // Scroll to where the head is and following picks up again.
        assert_eq!(rec_follow(&mut hold, &mut last, 1, (380.0, 480.0), 401.0, true), None);
        assert!(!hold);
        assert!(rec_follow(&mut hold, &mut last, 1, (380.0, 480.0), 476.0, true).is_some());
        // Scrolling right stops with the head at the right edge: that catches up too.
        let (mut hold, mut last) = (true, Some((1, 0.0, 100.0)));
        assert!(rec_follow(&mut hold, &mut last, 1, (420.0, 520.0), 520.0, true).is_some());
        assert!(!hold);
    }
}
