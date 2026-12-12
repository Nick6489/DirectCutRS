use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        mpsc::{self, Receiver, TryRecvError},
    },
};

use rungui::*;

use crate::{
    OpenDocument, OpenEditor, Session, announce,
    audio::{self, Playback, SaveProgress},
    codec,
    codec::{Clipboard, Frames, Info, Timeline},
    editkeys, focus,
    mp3::Result,
    report, settings, stream, timeline as timeline_control,
};

#[derive(Clone, Debug, PartialEq, Eq)]
struct TitleMarker {
    frame: usize,
    title: String,
}

/// The name CUE titles get when the sheet does not name them; manually added
/// cue points start here too.
const UNTITLED: &str = "Untitled";

/// The cue point name token that stands for the file the audio at the cue
/// point came from. It stays in the stored name and is replaced everywhere
/// the name is shown, written, or used, so a name follows its audio through
/// pastes and splits: a cue point added inside one file's audio keeps
/// naming that file even after the audio is copied into another window.
const FILE_TOKEN: &str = "$file";

/// The display name for a file: without its extension, the form a
/// track name reads.
fn source_name(path: &Path) -> String {
    path.file_stem()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// Keep the path as the identity, not just its display name.
fn source_identity(path: &Path) -> String {
    path.canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// The file identity that owns the frame `frame`, or `None` when the timeline
/// has no source information. A span starting exactly at `frame` owns it:
/// a cue point at the start of pasted audio names the file that was
/// pasted, which is the rule the boundary cue point is named by.
fn source_at(sources: &[(usize, String)], frame: usize) -> Option<&str> {
    let index = sources.partition_point(|(start, _)| *start <= frame);
    index.checked_sub(1).map(|index| sources[index].1.as_str())
}

/// Source spans for a crop of `range`, rebased so the crop starts at 0.
/// The file owning the range's first frame owns the crop's opening frames;
/// entries strictly inside the range are rebased the way
/// [`titles_in_range`] rebases cue points.
fn sources_in_range(
    sources: &[(usize, String)],
    range: &std::ops::Range<usize>,
) -> Vec<(usize, String)> {
    let mut result = Vec::new();
    if range.end > range.start
        && let Some(label) = source_at(sources, range.start)
    {
        result.push((0, label.to_string()));
    }
    for (frame, label) in sources
        .iter()
        .filter(|(frame, _)| *frame > range.start && *frame < range.end)
    {
        result.push((frame - range.start, label.clone()));
    }
    result
}

/// Move source spans through a frame splice, the way [`splice_titles`]
/// moves cue points, with one deliberate difference: a cue point at the
/// splice start stays put to mark the audio that begins there, while a
/// source span marks what its frames ARE, so spans are rebuilt from the
/// surviving ranges — the labels before the splice, the inserted block's
/// labels, then the labels after the splice, shifted — and runs of equal
/// labels are compressed back into spans. `inserted` is relative to the
/// block's start, its first entry at frame 0, and `added` is its length in
/// frames.
fn splice_spans(
    sources: &mut Vec<(usize, String)>,
    old_total: usize,
    start: usize,
    end: usize,
    inserted: &[(usize, String)],
    added: usize,
) {
    let mut rebuilt = sources_in_range(sources, &(0..start));
    for (frame, label) in inserted {
        rebuilt.push((start + frame, label.clone()));
    }
    for (frame, label) in sources_in_range(sources, &(end..old_total)) {
        rebuilt.push((frame + start + added, label));
    }
    rebuilt.sort_by_key(|(frame, _)| *frame);
    rebuilt.dedup_by(|later, earlier| later.1 == earlier.1);
    *sources = rebuilt;
}

/// The cue point name as shown, written, and used: `$file` inside a name
/// stands for the file the audio at the cue point came from. A timeline
/// without source information expands the token to an empty string.
fn expanded_title(title: &str, sources: &[(usize, String)], frame: usize) -> String {
    if !title.contains(FILE_TOKEN) {
        return title.to_string();
    }
    let file = source_at(sources, frame)
        .map(|path| source_name(Path::new(path)))
        .unwrap_or_default();
    title.replace(FILE_TOKEN, &file)
}

fn check_splice_format(destination: Info, incoming: Info) -> Result<()> {
    if incoming.rate() != destination.rate() {
        return Err(format!(
            "Sample rates must match. The incoming audio is {} Hz and the timeline is {} Hz. DirectCut does not resample audio.",
            incoming.rate(),
            destination.rate()
        )
        .into());
    }
    if incoming != destination {
        return Err(
            "The incoming audio must match the timeline's format and channel count.".into(),
        );
    }
    Ok(())
}

/// Whether two average bitrates differ at whole-kbps precision. A steady
/// 128 kbps file and a VBR stream averaging 128.03 are the same rate to a
/// listener; 128 and 192 are not.
fn bitrates_differ(left: Option<f64>, right: Option<f64>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => (left.round() as i64) != (right.round() as i64),
        _ => false,
    }
}

/// The spoken and displayed form of an average bitrate, such as `128 kbps`.
fn kbps_text(kbps: Option<f64>) -> String {
    match kbps {
        Some(kbps) => format!("{kbps:.0} kbps"),
        None => "an unknown bitrate".to_string(),
    }
}

/// A marked range longer than this many seconds is confirmed before a
/// paste replaces it. A range that long is usually the audio a previous
/// paste or insert left marked rather than something the user is aiming
/// at, and replacing it silently is how whole takes vanish; a shorter
/// range is the ordinary corrected-take edit and is not asked about.
const REPLACE_ASK_SECONDS: f64 = 10.0;

/// Whether a paste over a marked range of `length` frames asks before it
/// replaces.
fn replace_needs_confirm(length: usize, format: Info) -> bool {
    let seconds = length as f64 * format.samples() as f64 / f64::from(format.rate());
    seconds > REPLACE_ASK_SECONDS
}

/// Whether to offer a cue point at a just-combined file boundary: the
/// timeline already has cue points (dialog combining has no sheet to
/// respect, so nothing is asked), no cue point already starts exactly
/// there, and the boundary lies inside the audio — a boundary at the very
/// end would make a cue point with no track to name.
fn boundary_ask_wanted(titles: &[TitleMarker], frame: usize, total: usize) -> bool {
    frame < total && !titles.is_empty() && !titles.iter().any(|marker| marker.frame == frame)
}

/// What the jump dialog starts with: `t` and the title number when the
/// playhead sits at a title boundary — right after a title jump it is the
/// jumped-to title, and a plain seek onto a cue point's exact frame is
/// that title — otherwise the playhead's own time, so nudging it and
/// jumping again is a matter of editing the digits.
fn jump_initial_text(
    titles: &[TitleMarker],
    format: Info,
    anchor: Option<usize>,
    position: usize,
) -> String {
    if let Some(anchor) = anchor
        && marker_frame(titles, format, Some(anchor), position) == anchor
        && let Some(index) = titles.iter().position(|marker| marker.frame == anchor)
    {
        return format!("t{}", index + 1);
    }
    if let Some(index) = titles.iter().position(|marker| marker.frame == position) {
        return format!("t{}", index + 1);
    }
    time_text(format, position)
}

#[derive(Clone)]
struct Edit {
    frames: Frames,
    titles: Vec<TitleMarker>,
    /// Which file each run of frames came from: sorted `(frame, source path)`
    /// entries, the first always at frame 0, each entry covering the frames
    /// up to the next one. Cue point names carrying `$file` resolve against
    /// this, so it is kept exact through every edit the way the frames and
    /// the titles are.
    sources: Vec<(usize, String)>,
    cursor: usize,
    start: Option<usize>,
    end: Option<usize>,
    revision: u64,
}

impl Edit {
    fn selection(&self) -> Result<std::ops::Range<usize>> {
        match (self.start, self.end) {
            (Some(start), Some(end)) if start < end => Ok(start..end),
            _ => Err("Set a start marker and an end marker after it.".into()),
        }
    }
}

const SPEED_MIN: f32 = 0.25;
const SPEED_MAX: f32 = 4.0;

/// A scrub move plays about this much audio from the new position, so moving
/// the playhead is audible even while playback is stopped.
const SCRUB_SNAP_SECONDS: f64 = 0.1;

fn time_text(format: Info, frame: usize) -> String {
    let millis = audio::duration(format, frame).as_millis();
    format!(
        "{}:{:02}.{:03}",
        millis / 60_000,
        millis / 1000 % 60,
        millis % 1000
    )
}

fn frame_seconds(format: Info, frame: usize) -> f64 {
    frame as f64 * format.samples() as f64 / f64::from(format.rate())
}

/// Frames per second, rounded up. This is the largest scrub step: one second.
fn frames_per_second(format: Info) -> usize {
    (format.rate() as usize).div_ceil(format.samples())
}

/// The playback speeds offered in the Transport menu, from the minimum to the
/// maximum in 0.25x steps.
fn speed_steps() -> impl Iterator<Item = f32> {
    (0..16).map(|step| SPEED_MIN + 0.25 * step as f32)
}

/// A playback speed read from `settings.toml`, which can be edited by hand:
/// a value that is not a number becomes 1.00x, and anything else is brought
/// into range and onto the 0.25x steps the Transport menu offers.
fn saved_speed(speed: f32) -> f32 {
    if !speed.is_finite() {
        return 1.0;
    }
    (speed.clamp(SPEED_MIN, SPEED_MAX) * 4.0).round() / 4.0
}

/// The number of frames in a scrub snippet: about 0.1 seconds, at least one.
fn scrub_snap_frames(format: Info) -> usize {
    ((SCRUB_SNAP_SECONDS * f64::from(format.rate()) / format.samples() as f64).ceil() as usize)
        .max(1)
}

/// The spoken and displayed form of a scrub step, such as `1 frame (26 ms)`.
fn scrub_text(step: usize, format: Info) -> String {
    let millis =
        (step as f64 * format.samples() as f64 / f64::from(format.rate()) * 1000.0).round() as u64;
    if step == 1 {
        format!("1 frame ({millis} ms)")
    } else {
        format!("{step} frames ({millis} ms)")
    }
}

/// The scrub step after zooming. Zooming in halves the step, stopping at one
/// frame; zooming out doubles it. The caller clamps to one second of frames.
fn zoomed_scrub_step(step: usize, zoom_in: bool) -> usize {
    if zoom_in { (step / 2).max(1) } else { step * 2 }
}

/// Convert CUE start times into frame-aligned title markers. Entries outside the
/// timeline are dropped. If two titles share a frame, the later title wins,
/// which is the same rule used when an edit deletes a whole title.
fn cue_titles(entries: Vec<(f64, String)>, format: Info, total: usize) -> Vec<TitleMarker> {
    let mut markers = Vec::with_capacity(entries.len());
    for (seconds, title) in entries {
        if total == 0 || !seconds.is_finite() || seconds < 0.0 {
            continue;
        }
        let frame = (seconds * f64::from(format.rate()) / format.samples() as f64).round();
        if frame >= total as f64 {
            continue;
        }
        let title = title.trim();
        markers.push(TitleMarker {
            frame: frame as usize,
            title: title_name(title).into(),
        });
    }
    markers.sort_by_key(|marker| marker.frame);
    dedupe_titles(markers)
}

fn dedupe_titles(markers: Vec<TitleMarker>) -> Vec<TitleMarker> {
    let mut result: Vec<TitleMarker> = Vec::with_capacity(markers.len());
    for marker in markers {
        if result.last().is_some_and(|last| last.frame == marker.frame) {
            result.pop();
        }
        result.push(marker);
    }
    result
}

/// Move markers through a frame splice. A marker at the splice start survives;
/// titles strictly inside the replaced range disappear; later titles shift by
/// the length change. Duplicate starts keep the later title.
fn splice_titles(
    titles: &mut Vec<TitleMarker>,
    start: usize,
    end: usize,
    inserted: usize,
    total: usize,
) {
    let delta = inserted as isize - (end - start) as isize;
    let mut moved = Vec::with_capacity(titles.len());
    for marker in titles.drain(..) {
        let frame = if marker.frame <= start {
            marker.frame
        } else if marker.frame >= end {
            marker.frame.saturating_add_signed(delta)
        } else {
            continue;
        };
        if frame < total {
            moved.push(TitleMarker {
                frame,
                title: marker.title,
            });
        }
    }
    *titles = dedupe_titles(moved);
}

/// The frame ranges a split writes: one file per CUE title, each running to
/// the next title, and the last to the end of the timeline. Audio before the
/// first cue point belongs to no track and is left out, exactly as Trim
/// Archive leaves it out.
fn split_ranges(titles: &[TitleMarker], total: usize) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::with_capacity(titles.len());
    for (index, marker) in titles.iter().enumerate() {
        if marker.frame >= total {
            break;
        }
        let end = titles
            .get(index + 1)
            .map_or(total, |next| next.frame.min(total));
        if end > marker.frame {
            ranges.push(marker.frame..end);
        }
    }
    ranges
}

/// A path that does not exist: the first free numbered sibling of `path`.
fn safe_name(text: &str, fallback: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed
        .trim_start_matches('-')
        .trim_matches(['.', ' '])
        .to_string();
    let mut name: String = if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed
    }
    .chars()
    .take(100)
    .collect();
    name = name.trim_end_matches([' ', '.']).to_string();
    if name.is_empty() {
        return fallback.to_string();
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        name.insert(0, '_');
    }
    name
}

fn unique_split_path(path: PathBuf) -> PathBuf {
    if !path.exists() {
        return path;
    }
    let stem = path.file_stem().map_or_else(
        || "track".to_string(),
        |stem| stem.to_string_lossy().into_owned(),
    );
    let extension = path.extension().map_or_else(String::new, |extension| {
        extension.to_string_lossy().into_owned()
    });
    let parent = path.parent().map_or_else(PathBuf::new, Path::to_path_buf);
    for suffix in 2.. {
        let candidate = parent.join(format!("{stem} {suffix}.{extension}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!("a free file name always exists");
}

/// Write one split track to the first free numbered sibling of `suggested`,
/// never replacing an existing file. The export claims the name atomically
/// just before committing, so a racing writer or a foreign file is never
/// overwritten; a lost claim retries with the next free numbered name.
fn export_split_file(
    suggested: PathBuf,
    format: Info,
    frames: Frames,
) -> std::result::Result<PathBuf, String> {
    for _ in 0..1000 {
        let candidate = unique_split_path(suggested.clone());
        match audio::export_no_replace(&candidate, format, frames.clone()) {
            Ok(audio::NoReplace::Written(path)) => return Ok(path),
            Ok(audio::NoReplace::Existed) => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Err("Every numbered name for this track is already in use.".into())
}

/// Titles that survive cropping to `range`, rebased so the crop starts at 0.
/// A crop that starts inside a title synthesizes that title at the new start.
fn titles_in_range(titles: &[TitleMarker], range: &std::ops::Range<usize>) -> Vec<TitleMarker> {
    let mut result = Vec::new();
    if let Some(holder) = titles
        .iter()
        .rev()
        .find(|marker| marker.frame <= range.start)
    {
        result.push(TitleMarker {
            frame: 0,
            title: holder.title.clone(),
        });
    }
    for marker in titles
        .iter()
        .filter(|marker| marker.frame > range.start && marker.frame < range.end)
    {
        result.push(TitleMarker {
            frame: marker.frame - range.start,
            title: marker.title.clone(),
        });
    }
    result
}

fn cue_entries(
    titles: &[TitleMarker],
    sources: &[(usize, String)],
    format: Info,
    total: usize,
) -> Vec<(f64, String)> {
    titles
        .iter()
        .filter(|marker| marker.frame < total)
        .map(|marker| {
            (
                frame_seconds(format, marker.frame),
                expanded_title(&marker.title, sources, marker.frame),
            )
        })
        .collect()
}

/// The stored form of a cue point name: trimmed, with a blank entry becoming
/// the placeholder name. CUE sheets can carry empty titles; cue points added
/// here start from this rule too.
fn title_name(text: &str) -> &str {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        UNTITLED
    } else {
        trimmed
    }
}

/// Sorted insertion of a new cue point. The caller refuses frames that hold
/// another cue point or lie at the end of the audio, so this only places.
/// Returns where the marker was inserted.
fn insert_title(titles: &mut Vec<TitleMarker>, frame: usize, title: &str) -> usize {
    let position = titles.partition_point(|marker| marker.frame < frame);
    titles.insert(
        position,
        TitleMarker {
            frame,
            title: title_name(title).into(),
        },
    );
    position
}

/// Index of the cue point nearest `frame`. A tie goes to the earlier title,
/// which is the one the playhead has most recently passed.
fn nearest_title_index(titles: &[TitleMarker], frame: usize) -> Option<usize> {
    titles
        .iter()
        .enumerate()
        .min_by_key(|(index, marker)| (marker.frame.abs_diff(frame), *index))
        .map(|(index, _)| index)
}

/// Move every cue point by `delta` frames, clamped into the timeline. Cue
/// points that meet keep the later one, the same rule every other title move
/// uses. Order cannot invert when every marker moves by the same amount, so
/// no sort is needed.
fn shifted_titles(titles: &[TitleMarker], delta: isize, total: usize) -> Vec<TitleMarker> {
    let last = total.saturating_sub(1);
    dedupe_titles(
        titles
            .iter()
            .map(|marker| TitleMarker {
                frame: marker.frame.saturating_add_signed(delta).min(last),
                title: marker.title.clone(),
            })
            .collect(),
    )
}

/// The title containing `frame`: the last marker at or before it, if any.
fn title_at_frame(titles: &[TitleMarker], frame: usize) -> Option<usize> {
    titles.iter().rposition(|marker| marker.frame <= frame)
}

/// Index of the title before the one containing `frame`. Playback may already
/// have moved past a title start, so navigation is relative to the containing
/// title, not the raw playhead frame. At or before the first title this is
/// `None`, meaning go to the start of the timeline.
fn previous_title_index(titles: &[TitleMarker], frame: usize, total: usize) -> Option<usize> {
    if titles.is_empty() {
        return None;
    }
    if frame >= total {
        return Some(titles.len() - 1);
    }
    match title_at_frame(titles, frame) {
        Some(0) | None => None,
        Some(index) => Some(index - 1),
    }
}

/// Index of the title after the one containing `frame`. Before the first title
/// this is the first title; at or past the end of the timeline it is `None`,
/// meaning go to the end of the timeline.
fn next_title_index(titles: &[TitleMarker], frame: usize, total: usize) -> Option<usize> {
    if titles.is_empty() || frame >= total {
        return None;
    }
    match title_at_frame(titles, frame) {
        Some(index) => (index + 1 < titles.len()).then_some(index + 1),
        None => Some(0),
    }
}

/// How long after a title jump a marker command still snaps to that title's
/// start. Long enough to react to the jump announcement, short enough that a
/// deliberate mid-title marker is not hijacked.
const TITLE_MARKER_SNAP_SECONDS: f64 = 2.0;

/// The frame a marker command should use. Right after a title jump the playhead
/// has already moved past the title start, so use the navigation anchor while
/// the playhead is still inside that title and close to it.
fn marker_frame(
    titles: &[TitleMarker],
    format: Info,
    anchor: Option<usize>,
    position: usize,
) -> usize {
    let Some(anchor) = anchor else {
        return position;
    };
    let limit = (TITLE_MARKER_SNAP_SECONDS * f64::from(format.rate()) / format.samples() as f64)
        .round() as usize;
    if position >= anchor
        && position - anchor <= limit
        && title_at_frame(titles, anchor) == title_at_frame(titles, position)
    {
        anchor
    } else {
        position
    }
}

#[derive(Debug, PartialEq)]
enum JumpTarget {
    Time(f64),
    Title(usize),
}

fn parse_jump(text: &str) -> Result<JumpTarget> {
    let text = text.trim();
    if text.is_empty() {
        return Err("Enter a time, or t and a title number such as t24.".into());
    }
    if text.len() > 1 && matches!(text.as_bytes()[0], b't' | b'T') {
        let number: usize = text[1..]
            .trim()
            .parse()
            .map_err(|_| "Use t and a title number, for example t24.".to_string())?;
        if number == 0 {
            return Err("Title numbers start at 1.".into());
        }
        return Ok(JumpTarget::Title(number));
    }
    parse_timestamp(text).map(JumpTarget::Time)
}

/// Parse `ss`, `mm:ss`, or `hh:mm:ss` into seconds. Fractions are allowed in
/// the final part. A bare seconds value may exceed 59.
fn parse_timestamp(text: &str) -> Result<f64> {
    let text = text.trim();
    if text.is_empty() {
        return Err("Enter a time as ss, mm:ss, or hh:mm:ss.".into());
    }
    let parts: Vec<&str> = text.split(':').collect();
    if parts.len() > 3 {
        return Err("Use ss, mm:ss, or hh:mm:ss.".into());
    }
    let mut values = Vec::with_capacity(parts.len());
    for part in parts {
        let part = part.trim();
        if part.is_empty() {
            return Err("Each time part needs a number.".into());
        }
        let value: f64 = part
            .parse()
            .map_err(|_| format!("\"{part}\" is not a number."))?;
        if !value.is_finite() || value < 0.0 {
            return Err("Time values must be zero or greater.".into());
        }
        values.push(value);
    }
    let seconds = match values.as_slice() {
        [seconds] => *seconds,
        [minutes, seconds] => {
            if *seconds >= 60.0 {
                return Err("Seconds must be less than 60 in mm:ss.".into());
            }
            minutes * 60.0 + seconds
        }
        [hours, minutes, seconds] => {
            if *minutes >= 60.0 || *seconds >= 60.0 {
                return Err("Minutes and seconds must be less than 60 in hh:mm:ss.".into());
            }
            hours * 3600.0 + minutes * 60.0 + seconds
        }
        _ => unreachable!(),
    };
    Ok(seconds)
}

struct Insertion {
    path: PathBuf,
    /// The timeline revision when the insertion was requested, so an edit
    /// made while the file is read invalidates the insertion instead of
    /// landing at a position that no longer means what it did.
    revision: u64,
    position: usize,
    result: Result<Timeline>,
}

/// One split export: the name suggested for the track, its title number and
/// text, the source frame range, and the path actually written or the
/// failure. The written path can differ from the suggestion when the
/// suggested name was already in use.
struct SplitOutcome {
    suggested: PathBuf,
    number: usize,
    title: String,
    range: std::ops::Range<usize>,
    result: std::result::Result<PathBuf, String>,
}

/// What the split worker reports: the source it split, the folder it wrote
/// into, and one outcome per track in track order.
struct SplitMessage {
    combined: bool,
    source: PathBuf,
    folder: PathBuf,
    outcomes: Vec<SplitOutcome>,
}

struct Opened {
    timeline: Timeline,
    combined: bool,
    /// The lowest and highest average MP3 bitrate of the combined files, when
    /// they differ enough that Insert would ask before mixing them.
    mixed_bitrates: Option<(f64, f64)>,
    sources: Vec<(usize, String)>,
    protected_sources: Vec<ProtectedSource>,
    cue: Option<PathBuf>,
    cue_entries: Vec<(f64, String)>,
    cue_error: Option<String>,
}

struct ExportOutcome {
    written_cue: Option<(PathBuf, Vec<u8>)>,
    cue: Option<PathBuf>,
    /// An obsolete sidecar this window wrote earlier, removed on this save
    /// because the timeline no longer has any title markers.
    removed_cue: Option<PathBuf>,
    /// A failure that leaves the destination not matching the document: the
    /// CUE sheet could not be written, or a foreign sheet was preserved. The
    /// save stays incomplete until this is resolved.
    cue_error: Option<String>,
    /// Expected but empty: markers were expected and none remain. Pure
    /// information, not a failure.
    cue_note: Option<String>,
}

/// Why a save wrote no CUE sheet although markers were expected.
enum NoCue {
    /// An informational message when there are no pending CUE changes.
    Note(String),
    /// The destination keeps a CUE sheet this window did not write; it was
    /// preserved and its markers will resurface when the file is reopened.
    LeftInPlace(String),
}

type ExportResult = std::result::Result<ExportOutcome, String>;
type SaveMessage = (PathBuf, u64, ExportResult);
type SelectionMessage = (PathBuf, ExportResult);

struct Editor {
    /// Built from several files: `path` is only a suggested name, and no
    /// single source file stands behind the timeline.
    combined: bool,
    protected_sources: Vec<ProtectedSource>,
    window: Window,
    status: Label,
    activity: String,
    recovery: Option<String>,
    path: PathBuf,
    cue: Option<PathBuf>,
    destination: Option<PathBuf>,
    /// CUE sheets this window has written successfully, so
    /// an obsolete one can be removed and a foreign one never overwritten
    /// silently.
    saved_cues: Vec<(PathBuf, Vec<u8>)>,
    format: Info,
    edit: Edit,
    title_anchor: Option<usize>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    next_revision: u64,
    saved_revision: u64,
    playback: Option<Playback>,
    output: Option<audio::Output>,
    timeline: timeline_control::Timeline,
    /// Set by a scrub: the next refresh skips the status text rewrite, so a
    /// focused screen reader cannot announce its character changes.
    freeze_status: bool,
    device: Option<String>,
    speed: f32,
    scrub_step: usize,
    /// Loop segment scrub (/): a scrub move repeats a window one scrub step
    /// long, starting at the playhead, until it is stopped.
    scrub_loop: bool,
    /// Whether continuous playback continues from the playhead when a scrub
    /// snippet ends: Transport > Continue Playback After Scrubbing.
    resume_after_scrub: bool,
    announce_titles: bool,
    last_title: Option<usize>,
    device_items: Vec<(Option<String>, CheckMenuItem)>,
    speed_items: Vec<(f32, CheckMenuItem)>,
    session: Session,
    _open_document: OpenDocument,
    save: Option<Receiver<SaveMessage>>,
    save_selection: Option<Receiver<SelectionMessage>>,
    split: Option<Receiver<SplitMessage>>,
    insert: Option<Receiver<Insertion>>,
    analyze: Option<Receiver<Result<String>>>,
}

#[derive(Clone, Copy)]
enum Command {
    Open,
    Save,
    SaveAs,
    SaveSelection,
    SplitTracks,
    Analyze,
    Close,
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    Duplicate,
    InsertFile,
    Delete,
    Crop,
    SelectAll,
    SelectToFileStart,
    SelectToFileEnd,
    Clear,
    Beginning,
    End,
    Move(i32, bool),
    StartMarker,
    EndMarker,
    GoStart,
    GoEnd,
    SelectionHome,
    SelectionEnd,
    SelectionStartBack,
    SelectionStartForward,
    SelectionEndBack,
    SelectionEndForward,
    PlayStop,
    PausePlay,
    SpeedUp,
    SpeedDown,
    ResetSpeed,
    ZoomIn,
    ZoomOut,
    Preview,
    ReportPosition,
    ReportSelection,
    JumpTo,
    PreviousTitle,
    NextTitle,
    GoToTitle,
    ReadTitles,
    AddTitle,
    RenameTitle,
    DeleteTitle,
    MoveNearestTitle,
    ShiftTitlesBack,
    ShiftTitlesForward,
    Status,
    Help,
}

pub fn choose_files(parent: Window, session: &Session) {
    let paths = FileDialog::new()
        .title("Open audio files")
        .filter("Audio", &["mp3", "mp2", "aac"])
        .open_many(Some(parent));
    match paths.as_slice() {
        [] => {}
        [path] => open_file(parent, path.clone(), session),
        _ => open_paths(parent, paths, session),
    }
}

/// Natural filename ordering, using numeric runs as numbers rather than text.
/// The original paths remain intact: only the ordering of imports changes.
fn natural_path_cmp(left: &Path, right: &Path) -> std::cmp::Ordering {
    let a = name(left).to_lowercase();
    let b = name(right).to_lowercase();
    let mut a = a.chars().peekable();
    let mut b = b.chars().peekable();
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let mut first = String::new();
                let mut second = String::new();
                while a.peek().is_some_and(|c| c.is_ascii_digit()) {
                    first.push(a.next().unwrap());
                }
                while b.peek().is_some_and(|c| c.is_ascii_digit()) {
                    second.push(b.next().unwrap());
                }
                let first_trimmed = first.trim_start_matches('0');
                let second_trimmed = second.trim_start_matches('0');
                let cmp = first_trimmed
                    .len()
                    .cmp(&second_trimmed.len())
                    .then_with(|| first_trimmed.cmp(second_trimmed));
                if cmp != std::cmp::Ordering::Equal {
                    return cmp;
                }
                // For equal numbers, the shorter spelling comes first.
                let cmp = first.len().cmp(&second.len());
                if cmp != std::cmp::Ordering::Equal {
                    return cmp;
                }
            }
            (Some(x), Some(y)) => {
                let cmp = x.cmp(&y);
                if cmp != std::cmp::Ordering::Equal {
                    return cmp;
                }
                a.next();
                b.next();
            }
        }
    }
}

/// The volume and file index that identify a file whatever its path. `None`
/// when the file system does not supply a usable index: some network and
/// virtual drives refuse the query or report zero for every file.
#[cfg(windows)]
fn import_file_id(path: &Path) -> std::io::Result<Option<(u32, u64)>> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle},
    };
    let file = fs::File::open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle() as isize), &mut info) }
        .is_err()
    {
        return Ok(None);
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok((index != 0).then_some((info.dwVolumeSerialNumber, index)))
}

/// Preserve file identities at import so moving an input cannot defeat the
/// source guard or make an unrelated existing export impossible to save.
#[derive(Clone)]
struct ProtectedPath {
    path: PathBuf,
    #[cfg(windows)]
    identity: Option<(u32, u64)>,
}

impl ProtectedPath {
    fn capture(path: &Path) -> Self {
        Self {
            path: std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()),
            #[cfg(windows)]
            identity: import_file_id(path).ok().flatten(),
        }
    }

    fn matches(&self, path: &Path) -> std::io::Result<bool> {
        if same_path(path, &self.path) {
            return Ok(true);
        }
        #[cfg(windows)]
        if let Some(identity) = self.identity {
            match import_file_id(path) {
                Ok(candidate) => return Ok(candidate == Some(identity)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }
}

#[derive(Clone)]
pub(crate) struct ProtectedSource {
    audio: ProtectedPath,
    cue: ProtectedPath,
}

impl ProtectedSource {
    fn capture(path: &Path) -> Self {
        Self {
            audio: ProtectedPath::capture(path),
            cue: ProtectedPath::capture(&path.with_extension("cue")),
        }
    }
}

fn check_source_destination(path: &Path, sources: &[ProtectedSource]) -> Result<()> {
    let cue = path.with_extension("cue");
    for source in sources {
        if source.audio.matches(path)? || source.cue.matches(&cue)? {
            return Err(format!("Choose a different file name. DirectCut does not overwrite source audio or CUE sheets: {}.", source.audio.path.display()).into());
        }
    }
    Ok(())
}

/// Compare components so Disc 2 stays before Disc 10 and tracks from separate
/// discs never interleave. Within each folder the existing natural order applies.
fn natural_import_cmp(left: &Path, right: &Path) -> std::cmp::Ordering {
    let mut left_parts = left.components();
    let mut right_parts = right.components();
    loop {
        match (left_parts.next(), right_parts.next()) {
            (Some(a), Some(b)) => {
                let order = natural_path_cmp(Path::new(a.as_os_str()), Path::new(b.as_os_str()));
                if order != std::cmp::Ordering::Equal {
                    return order;
                }
            }
            (None, None) => return left.cmp(right),
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
        }
    }
}

/// The audio files found for an import, in import order, and everything that
/// was skipped although it may hold audio, each described for the user.
#[derive(Debug)]
struct FoundAudio {
    paths: Vec<PathBuf>,
    /// Where each file was found. It differs from `paths` only for a file
    /// reached through a shortcut, which is ordered by the shortcut's name
    /// and place rather than its target's.
    listed: Vec<PathBuf>,
    problems: Vec<String>,
}

fn is_shortcut(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("lnk"))
}

/// The target stored in an Explorer shortcut, or `None` when it points at
/// something without a path, such as a Control Panel page. The target is only
/// read, never searched for, so a broken shortcut cannot bring up a dialog.
#[cfg(windows)]
fn shortcut_target(path: &Path) -> Result<Option<PathBuf>> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, IPersistFile, STGM_READ,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{Interface, PCWSTR};

    struct Com(bool);
    impl Drop for Com {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut target = [0u16; 1024];
    unsafe {
        // Declared before the interfaces, so it is released after them. A
        // thread already initialized another way can still use COM.
        let _com = Com(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.cast::<IPersistFile>()?
            .Load(PCWSTR(wide.as_ptr()), STGM_READ)?;
        link.GetPath(&mut target, std::ptr::null_mut(), 0)?;
    }
    let length = target.iter().position(|&unit| unit == 0).unwrap_or(0);
    Ok((length > 0).then(|| PathBuf::from(std::ffi::OsString::from_wide(&target[..length]))))
}

#[cfg(not(windows))]
fn shortcut_target(_path: &Path) -> Result<Option<PathBuf>> {
    Ok(None)
}

/// The name a shortcut's target is ordered by: the shortcut's own, with the
/// target's extension in place of `.lnk`.
fn shortcut_listing(shortcut: &Path, target: &Path) -> PathBuf {
    let listed = shortcut.with_extension("");
    if is_supported_file(&listed) {
        return listed;
    }
    let mut name = listed.into_os_string();
    name.push(".");
    name.push(target.extension().unwrap_or_default());
    name.into()
}

#[cfg(test)]
fn collect_audio_paths(inputs: Vec<PathBuf>) -> std::io::Result<Vec<PathBuf>> {
    collect_audio_paths_cancel(inputs, &std::sync::atomic::AtomicBool::new(false))
        .map(|found| found.paths)
}

/// Expand folders copied from Explorer. Shortcuts and symbolic links to audio
/// files are followed. Those to folders are followed only when the user chose
/// them directly: inside a folder they could lead anywhere, so they are
/// reported in `problems`, as is a folder that cannot be read, and the rest of
/// the import goes on. An audio file that cannot be read stays in the list, so
/// opening or combining it names the file. Only cancelling is an error.
fn collect_audio_paths_cancel(
    inputs: Vec<PathBuf>,
    cancelled: &std::sync::atomic::AtomicBool,
) -> std::io::Result<FoundAudio> {
    fn check(cancelled: &std::sync::atomic::AtomicBool) -> std::io::Result<()> {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(std::io::Error::other("Import cancelled"));
        }
        Ok(())
    }
    struct Scan<'a> {
        /// Each file's listed path, then its real path.
        files: Vec<(PathBuf, PathBuf)>,
        problems: Vec<String>,
        folders: std::collections::HashSet<PathBuf>,
        cancelled: &'a std::sync::atomic::AtomicBool,
    }
    fn visit(scan: &mut Scan, path: &Path, depth: usize) -> std::io::Result<()> {
        check(scan.cancelled)?;
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) => {
                if is_supported_file(path) {
                    scan.files.push((path.to_path_buf(), path.to_path_buf()));
                } else {
                    scan.problems.push(format!("{}: {error}", path.display()));
                }
                return Ok(());
            }
        };
        // Symbolic links and junctions both count here. Other reparse points,
        // such as deduplicated or cloud files, are ordinary files to a reader.
        let link = metadata.file_type().is_symlink();
        if !(metadata.is_dir() || link && path.is_dir()) {
            if is_supported_file(path) {
                scan.files.push((path.to_path_buf(), path.to_path_buf()));
            } else if is_shortcut(path) {
                return follow(scan, path, depth);
            }
            return Ok(());
        }
        if link && depth > 0 {
            scan.problems.push(format!(
                "{}: a link to another folder, not followed",
                path.display()
            ));
            return Ok(());
        }
        if !scan.folders.insert(canonical(path)) {
            return Ok(());
        }
        if depth > 32 {
            scan.problems.push(format!(
                "{}: folder nesting exceeds 32 levels",
                path.display()
            ));
            return Ok(());
        }
        let entries = match fs::read_dir(path) {
            Ok(entries) => entries,
            Err(error) => {
                scan.problems.push(format!("{}: {error}", path.display()));
                return Ok(());
            }
        };
        for entry in entries {
            match entry {
                Ok(entry) => visit(scan, &entry.path(), depth + 1)?,
                Err(error) => {
                    scan.problems.push(format!("{}: {error}", path.display()));
                    break;
                }
            }
        }
        Ok(())
    }
    fn follow(scan: &mut Scan, shortcut: &Path, depth: usize) -> std::io::Result<()> {
        let target = match shortcut_target(shortcut) {
            Ok(Some(target)) => target,
            Ok(None) => return Ok(()),
            Err(error) => {
                scan.problems.push(format!(
                    "{}: the shortcut could not be read. {error}",
                    shortcut.display()
                ));
                return Ok(());
            }
        };
        if target.is_dir() {
            if depth == 0 {
                return visit(scan, &target, depth);
            }
            scan.problems.push(format!(
                "{}: a shortcut to the folder {}, not followed",
                shortcut.display(),
                target.display()
            ));
        } else if is_supported_file(&target) && target.exists() {
            scan.files
                .push((shortcut_listing(shortcut, &target), target));
        } else if !target.exists() && (is_supported_file(&target) || target.extension().is_none()) {
            scan.problems.push(format!(
                "{}: the shortcut's target {} was not found",
                shortcut.display(),
                target.display()
            ));
        }
        Ok(())
    }
    /// Some virtual drives cannot resolve a path they can still read.
    fn canonical(path: &Path) -> PathBuf {
        fs::canonicalize(path)
            .or_else(|_| std::path::absolute(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
    let mut scan = Scan {
        files: Vec::new(),
        problems: Vec::new(),
        folders: std::collections::HashSet::new(),
        cancelled,
    };
    for path in inputs {
        visit(&mut scan, &path, 0)?;
    }
    scan.files
        .sort_by(|(a, _), (b, _)| natural_import_cmp(a, b));
    let mut found = FoundAudio {
        paths: Vec::with_capacity(scan.files.len()),
        listed: Vec::with_capacity(scan.files.len()),
        problems: scan.problems,
    };
    let mut seen = std::collections::HashSet::new();
    #[cfg(windows)]
    let mut identities = std::collections::HashSet::new();
    for (listed, path) in scan.files {
        check(cancelled)?;
        if !seen.insert(canonical(&path)) {
            continue;
        }
        #[cfg(windows)]
        if let Ok(Some(identity)) = import_file_id(&path)
            && !identities.insert(identity)
        {
            continue;
        }
        found.listed.push(listed);
        found.paths.push(path);
    }
    Ok(found)
}

/// The first few scan problems as lines for a message, and how many more
/// there were.
fn problems_text(problems: &[String]) -> String {
    const SHOWN: usize = 5;
    let mut text = problems
        .iter()
        .take(SHOWN)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    if problems.len() > SHOWN {
        text.push_str(&format!("\nand {} more", problems.len() - SHOWN));
    }
    text
}

/// Keep the event loop responsive; cancellation discards all worker output.
fn import_task<T: Send + 'static>(
    parent: Window,
    title: &str,
    work: impl FnOnce(Arc<std::sync::atomic::AtomicBool>) -> Result<T> + Send + 'static,
) -> Option<Result<T>> {
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_cancel = cancelled.clone();
    let (sender, receiver) = mpsc::channel();
    if let Err(error) = std::thread::Builder::new()
        .name("Batch import".into())
        .spawn(move || {
            let _ = sender.send(work(worker_cancel));
        })
    {
        return Some(Err(error.into()));
    }
    let window = Window::new(title);
    let column = VBox::new(window);
    column.set_padding(12);
    Label::new(
        column,
        "Reading files. Cancel stops this import without opening a document.",
    );
    let cancel = Button::new(column, "Cancel");
    cancel.on_click(move || window.hide());
    window.on_cancel(move || window.hide());
    let result = Rc::new(RefCell::new(None));
    let output = result.clone();
    let timer = Timer::every(50, move || {
        let value = match receiver.try_recv() {
            Ok(value) => value,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("The import worker stopped.".into()),
        };
        *output.borrow_mut() = Some(value);
        window.hide();
    });
    let previous_focus = focus::capture(parent);
    window.run_modal(Some(parent));
    timer.stop();
    cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
    window.close();
    focus::restore(previous_focus, &parent);
    result.borrow_mut().take()
}

/// Opening more separate windows than this is confirmed first: a pasted
/// folder can hold hundreds of files.
const MANY_WINDOWS: usize = 20;

/// One entry point for Open-many, Explorer clipboard, and future drop handlers.
fn open_paths(parent: Window, inputs: Vec<PathBuf>, session: &Session) {
    // With no folder involved there is nothing to search when at most one
    // supported file was chosen, so no progress window comes up for it.
    if !inputs.iter().any(|path| path.is_dir() || is_shortcut(path)) {
        let mut files = inputs.iter().filter(|path| is_supported_file(path));
        match (files.next(), files.next()) {
            (None, _) => {
                show_error(parent, "No MP3, MP2, or AAC files were found.");
                return;
            }
            (Some(path), None) => {
                open_file(parent, path.clone(), session);
                return;
            }
            _ => {}
        }
    }
    let _opening = session.opening_document();
    let Some(result) = import_task(parent, "Inspecting audio folders", move |cancelled| {
        Ok(collect_audio_paths_cancel(inputs, &cancelled)?)
    }) else {
        return;
    };
    let FoundAudio {
        paths,
        listed,
        problems,
    } = match result {
        Ok(found) => found,
        Err(error) => {
            show_error(
                parent,
                &format!("Could not inspect the selected files or folders. {error}"),
            );
            return;
        }
    };
    if paths.is_empty() {
        let mut message = "No MP3, MP2, or AAC files were found.".to_string();
        if !problems.is_empty() {
            message.push_str(&format!(
                "\n\nThese were skipped:\n{}",
                problems_text(&problems)
            ));
        }
        show_error(parent, &message);
        return;
    }
    if paths.len() == 1 {
        if !problems.is_empty() {
            show_error(
                parent,
                &format!(
                    "One audio file was found and will be opened. These were skipped:\n{}",
                    problems_text(&problems)
                ),
            );
        }
        open_file(parent, paths[0].clone(), session);
        return;
    }
    let unread = if problems.is_empty() {
        String::new()
    } else {
        format!(
            "These were skipped, and any audio in them is not included:\n{}\n\n",
            problems_text(&problems)
        )
    };
    let through = match paths.iter().zip(&listed).filter(|(a, b)| a != b).count() {
        0 => String::new(),
        count => format!(", {count} of them through shortcuts"),
    };
    let previous_focus = focus::capture(parent);
    let answer = message_box(
        Some(parent),
        MessageKind::Question,
        Buttons::YesNoCancel,
        "Open multiple audio files",
        &format!(
            "{unread}Found {} supported audio files{through}. Combine them into one editing window with a CUE track for each file?\n\nYes: Combine in natural filename order.\nNo: Open individual windows.\nCancel: Do nothing.\n\nExisting CUE sheets are not imported when combining. Their ordering and titles will be replaced by filename order and one track per file.\n\nNo original files will be modified.",
            paths.len()
        ),
    );
    focus::restore(previous_focus, &parent);
    match answer {
        Answer::Yes => open_combined(parent, paths, &listed, session),
        Answer::No => {
            if paths.len() > MANY_WINDOWS {
                let previous_focus = focus::capture(parent);
                let answer = message_box(
                    Some(parent),
                    MessageKind::Warning,
                    Buttons::YesNo,
                    "Open many windows?",
                    &format!(
                        "This opens {} separate editor windows. Open them all?",
                        paths.len()
                    ),
                );
                focus::restore(previous_focus, &parent);
                if answer != Answer::Yes {
                    return;
                }
            }
            for path in paths {
                open_file(parent, path, session);
            }
        }
        _ => {}
    }
}

/// Parse the complete batch before opening an editor. On format mismatch or
/// damaged input, abort without creating a partial combined document.
fn build_combined(paths: &[PathBuf], cancelled: &std::sync::atomic::AtomicBool) -> Result<Opened> {
    let mut protected_sources = Vec::with_capacity(paths.len());
    let mut combined: Option<Timeline> = None;
    let mut bitrates: Option<(f64, f64)> = None;
    let mut sources = Vec::with_capacity(paths.len());
    let mut cue_entries = Vec::with_capacity(paths.len());
    for path in paths {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("Import cancelled".into());
        }
        let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut incoming = codec::open(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
        if incoming.frames.is_empty() || incoming.has_gaps() {
            return Err(format!("{} has no usable audio or contains damaged/discontinuous audio. Repair it individually before combining.", path.display()).into());
        }
        if incoming.info.kind() == codec::Kind::Mp3
            && let Some(kbps) = codec::average_kbps(incoming.info, &incoming.frames)
        {
            bitrates =
                Some(bitrates.map_or((kbps, kbps), |(low, high)| (low.min(kbps), high.max(kbps))));
        }
        let offset = combined
            .as_ref()
            .map_or(0, |timeline| timeline.frames.len());
        if let Some(ref mut current) = combined {
            check_splice_format(current.info, incoming.info)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            current.frames.append(&mut incoming.frames);
        } else {
            combined = Some(incoming);
        }
        let format = combined.as_ref().unwrap().info;
        protected_sources.push(ProtectedSource::capture(path));
        sources.push((offset, source_identity(path)));
        cue_entries.push((frame_seconds(format, offset), FILE_TOKEN.to_string()));
    }
    Ok(Opened {
        timeline: combined.ok_or("No audio files to combine")?,
        combined: true,
        mixed_bitrates: bitrates.filter(|&(low, high)| bitrates_differ(Some(low), Some(high))),
        protected_sources,
        sources,
        cue: None,
        cue_entries,
        cue_error: None,
    })
}

/// A suggested document name only: combining never creates an audio file.
fn combined_path(paths: &[PathBuf]) -> PathBuf {
    fn separator(c: char) -> bool {
        c.is_whitespace() || matches!(c, '-' | '_' | '.')
    }
    fn stem(path: &Path) -> String {
        let value = path.file_stem().unwrap_or_default().to_string_lossy();
        let without_number = value.trim_start_matches(|c: char| c.is_ascii_digit());
        if without_number.starts_with(separator) {
            without_number.trim_start_matches(separator).to_string()
        } else {
            value.into_owned()
        }
    }
    let Some(first) = paths.first() else {
        return PathBuf::from("Untitled compilation.mp3");
    };
    let names: Vec<_> = paths.iter().map(|path| stem(path)).collect();
    let mut prefix = names[0].clone();
    for name in &names[1..] {
        let length: usize = prefix
            .chars()
            .zip(name.chars())
            .take_while(|(a, b)| a == b)
            .map(|(c, _)| c.len_utf8())
            .sum();
        prefix.truncate(length);
    }
    // Discard partial words, rather than turning "Winter"/"Winds" into "Win".
    if names
        .iter()
        .any(|name| name.len() > prefix.len() && !name[prefix.len()..].starts_with(separator))
        && !prefix.ends_with(separator)
    {
        prefix.truncate(prefix.rfind(separator).unwrap_or(0));
    }
    let prefix = prefix.trim_matches(separator);
    let meaningful = prefix.chars().filter(|c| c.is_alphabetic()).count() >= 3
        && !matches!(
            prefix.to_ascii_lowercase().as_str(),
            "track" | "part" | "disc" | "audio"
        );
    let mut folder = first.parent();
    while let Some(parent) = folder {
        if paths
            .iter()
            .all(|path| path.parent().is_some_and(|p| p.starts_with(parent)))
        {
            break;
        }
        folder = parent.parent();
    }
    let folder_name = folder
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy());
    let title = if meaningful {
        prefix
    } else {
        folder_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or("Untitled compilation")
    };
    let extension = first
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("mp3");
    first.with_file_name(format!("{title}.{extension}"))
}

fn open_combined(parent: Window, paths: Vec<PathBuf>, listed: &[PathBuf], session: &Session) {
    let path = combined_path(listed);
    let document = session.opening_document();
    match import_task(parent, "Combining audio files", move |cancelled| {
        build_combined(&paths, &cancelled)
    }) {
        Some(Ok(opened)) => {
            if let Some((low, high)) = opened.mixed_bitrates {
                let previous_focus = focus::capture(parent);
                let answer = message_box(
                    Some(parent),
                    MessageKind::Warning,
                    Buttons::YesNo,
                    "Combine different bitrates?",
                    &format!(
                        "The average bitrates of these files range from about {} to about {}.\r\n\r\nThe export may use variable bitrate (VBR) without re-encoding. Check whether your destination requires constant bitrate (CBR). Combine them anyway?",
                        kbps_text(Some(low)),
                        kbps_text(Some(high)),
                    ),
                );
                focus::restore(previous_focus, &parent);
                if answer != Answer::Yes {
                    return;
                }
            }
            create(path, opened, session.clone(), document);
        }
        Some(Err(error)) => show_error(parent, &format!("Could not combine files: {error}")),
        None => {}
    }
}

/// Open the audio files on the Explorer clipboard. A file manager copy puts
/// its file list on the clipboard as an HDROP; every supported file it holds
/// is opened the way the Open dialog would, and a clipboard without one is
/// reported. This is the blank window's paste: an editor's Ctrl+V pastes
/// audio frames and stays untouched.
pub fn paste_files_from_clipboard(parent: Window, session: &Session) {
    #[cfg(windows)]
    {
        open_paths(parent, clipboard_file_paths(), session);
    }
    #[cfg(not(windows))]
    {
        let _ = (parent, session);
    }
}

/// Whether a file is one this build can open.
fn is_supported_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref(),
        Some("mp3" | "mp2" | "aac")
    )
}

/// The file paths of the clipboard's HDROP object, empty when the clipboard
/// holds no file list or cannot be read.
#[cfg(windows)]
fn clipboard_file_paths() -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    const CF_HDROP: u32 = 15;
    unsafe {
        if OpenClipboard(None).is_err() {
            return Vec::new();
        }
        let mut paths = Vec::new();
        if let Ok(handle) = GetClipboardData(CF_HDROP) {
            let drop = HDROP(handle.0);
            let count = DragQueryFileW(drop, u32::MAX, None);
            for index in 0..count {
                let len = DragQueryFileW(drop, index, None);
                if len > 0 {
                    let mut name = vec![0; len as usize + 1];
                    let read = DragQueryFileW(drop, index, Some(&mut name)) as usize;
                    if read > 0 && read < name.len() {
                        paths.push(PathBuf::from(std::ffi::OsString::from_wide(&name[..read])));
                    }
                }
            }
        }
        let _ = CloseClipboard();
        paths
    }
}

pub fn open_file(parent: Window, path: PathBuf, session: &Session) {
    let path = match std::path::absolute(&path) {
        Ok(absolute) => absolute,
        Err(error) => {
            show_error(
                parent,
                &format!("Could not open {}. {error}", path.display()),
            );
            return;
        }
    };
    let (sender, receiver) = mpsc::channel();
    let input = path.clone();
    let started = std::thread::Builder::new()
        .name("Audio import".into())
        .spawn(move || {
            let result = fs::read(&input)
                .map_err(Into::into)
                .and_then(|bytes| codec::open(&bytes))
                .map(|timeline| {
                    let cue_path = input.with_extension("cue");
                    let mut cue = None;
                    let mut cue_entries = Vec::new();
                    let mut cue_error = None;
                    match stream::read_cue(&cue_path) {
                        Ok(entries) => {
                            cue = Some(cue_path);
                            cue_entries = entries;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            cue_error =
                                Some(format!("Could not read {}: {error}", cue_path.display()));
                        }
                    }
                    Opened {
                        timeline,
                        combined: false,
                        mixed_bitrates: None,
                        sources: vec![(0, source_identity(&input))],
                        protected_sources: vec![ProtectedSource::capture(&input)],
                        cue,
                        cue_entries,
                        cue_error,
                    }
                });
            let _ = sender.send(result);
        });
    if let Err(error) = started {
        show_error(
            parent,
            &format!("Could not open {}. {error}", path.display()),
        );
        return;
    }
    let session = session.clone();
    let mut document = Some(session.opening_document());
    let timer = Rc::new(std::cell::Cell::new(None::<Timer>));
    let handle = Timer::every(50, {
        let timer = timer.clone();
        move || {
            let result = match receiver.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Err("The import worker stopped.".into()),
            };
            if let Some(timer) = timer.take() {
                timer.stop();
            }
            match result {
                Ok(opened) => {
                    if let Some(document) = document.take() {
                        create(path.clone(), opened, session.clone(), document);
                    }
                }
                Err(error) => show_error(
                    parent,
                    &format!("Could not open {}. {error}", path.display()),
                ),
            }
        }
    });
    timer.set(Some(handle));
}

fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn audio_destination(path: &Path, format: Info) -> PathBuf {
    let extension = format.extension();
    if path
        .extension()
        .is_some_and(|given| given.eq_ignore_ascii_case(extension))
    {
        path.to_path_buf()
    } else {
        path.with_extension(extension)
    }
}

fn same_path(left: &Path, right: &Path) -> bool {
    if let (Ok(left), Ok(right)) = (left.canonicalize(), right.canonicalize()) {
        return left == right;
    }
    left.to_string_lossy()
        .eq_ignore_ascii_case(&right.to_string_lossy())
}

fn cue_message(outcome: &ExportOutcome) -> String {
    if let Some(cue) = &outcome.cue {
        format!(" CUE sheet: {}.", name(cue))
    } else if let Some(removed) = &outcome.removed_cue {
        format!(
            " Removed the obsolete CUE sheet {}, which this window wrote earlier.",
            name(removed)
        )
    } else if let Some(error) = &outcome.cue_error {
        format!(" The CUE sheet was not written. {error}")
    } else if let Some(note) = &outcome.cue_note {
        format!(" {note}")
    } else {
        String::new()
    }
}

fn saved_message(path: &Path, outcome: &ExportOutcome) -> String {
    format!("Saved {}.{}", name(path), cue_message(outcome))
}

/// Export the audio, then the CUE sheet when there are title markers. When
/// markers were expected but none remain, `no_cue_note` explains why nothing
/// was written, and `obsolete` — a CUE sheet this window wrote earlier at
/// this destination — is removed so stale markers cannot resurface.
#[expect(
    clippy::too_many_arguments,
    reason = "Export coordinates audio, CUE ownership, obsolete-sidecar cleanup, and progress"
)]
fn export_with_cue(
    path: &Path,
    format: Info,
    frames: Frames,
    cue: Option<(PathBuf, Vec<(f64, String)>)>,
    no_cue: Option<NoCue>,
    obsolete: Option<(PathBuf, Vec<u8>)>,
    expected_cue: Option<Vec<u8>>,
    progress: &SaveProgress,
) -> ExportResult {
    audio::export(path, format, frames, progress).map_err(|error| error.to_string())?;
    let mut outcome = ExportOutcome {
        cue: None,
        written_cue: None,
        removed_cue: None,
        cue_error: None,
        cue_note: None,
    };
    if let Some((cue_path, entries)) = cue {
        match stream::write_editor_cue(&cue_path, &name(path), &entries, expected_cue.as_deref()) {
            Ok(contents) => {
                outcome.written_cue = Some((cue_path.clone(), contents));
                outcome.cue = Some(cue_path);
            }
            Err(error) => {
                outcome.cue_error =
                    Some(format!("Could not write {}: {error}", cue_path.display()));
            }
        }
    } else if let Some(no_cue) = no_cue {
        if let Some((removed, expected)) = obsolete.filter(|(removed, _)| removed.exists()) {
            match fs::read(&removed).and_then(|actual| {
                if actual == expected {
                    fs::remove_file(&removed)
                } else {
                    Err(std::io::Error::other(
                        "The existing CUE changed and was left in place.",
                    ))
                }
            }) {
                Ok(()) => outcome.removed_cue = Some(removed),
                Err(error) => {
                    outcome.cue_error = Some(format!(
                        "The old CUE sheet {} is obsolete but could not be removed: {error}",
                        removed.display()
                    ));
                }
            }
        }
        if outcome.removed_cue.is_none() && outcome.cue.is_none() && outcome.cue_error.is_none() {
            match no_cue {
                NoCue::Note(note) => outcome.cue_note = Some(note),
                NoCue::LeftInPlace(message) => outcome.cue_error = Some(message),
            }
        }
    }
    Ok(outcome)
}

/// The reviewable split report: one line per track with the file that was
/// written (or the failure), the source title, and the exact time range.
fn split_report_text(message: &SplitMessage, format: Info) -> String {
    let written = message
        .outcomes
        .iter()
        .filter(|outcome| outcome.result.is_ok())
        .count();
    let mut text = format!(
        "Split report\r\nSource: {}\r\nFolder: {}\r\n{} of {} file(s) written.\r\n",
        if message.combined {
            format!("{} (combined from several files)", name(&message.source))
        } else {
            message.source.display().to_string()
        },
        message.folder.display(),
        written,
        message.outcomes.len(),
    );
    for outcome in &message.outcomes {
        text.push_str("\r\n");
        let range = format!(
            "{} to {}",
            time_text(format, outcome.range.start),
            time_text(format, outcome.range.end),
        );
        let track = format!("Title {}: {}.", outcome.number, title_name(&outcome.title),);
        match &outcome.result {
            Ok(path) => {
                text.push_str(&format!("{} - {track} {range}. Written.", name(path),));
                if path != &outcome.suggested {
                    text.push_str(&format!(
                        " The suggested name {} was already in use.",
                        name(&outcome.suggested),
                    ));
                }
            }
            Err(error) => text.push_str(&format!(
                "{} - {track} {range}. FAILED: {error}",
                name(&outcome.suggested),
            )),
        }
    }
    text.push_str("\r\n");
    text
}

pub(crate) fn show_error(window: Window, error: &str) {
    // Whatever held keyboard focus in this window before the box appeared
    // is asked for again afterwards; when nothing did (the box was opened
    // from a menu, for instance), the window itself is focused.
    let focus = focus::capture(window);
    message_box(
        Some(window),
        MessageKind::Error,
        Buttons::Ok,
        "DirectCut RS",
        error,
    );
    focus::restore(focus, &window);
}

/// The sections of the hotkeys document: what a group drives, then each
/// shortcut with its action. Help > Keyboard Shortcuts shows this list.
const HOTKEY_SECTIONS: &[(&str, &[(&str, &str)])] = &[
    (
        "Transport",
        &[
            (
                "Space",
                "Play, resume a pause, or stop and return to the playback start",
            ),
            (
                "Ctrl+Space",
                "Pause or resume; pausing leaves the playhead at the pause position",
            ),
            ("Shift+Space", "Preview the marked range and stop"),
            (
                "Shift+= or Shift+-",
                "Increase or decrease playback speed in 0.25x steps, from 0.25x to 4.00x",
            ),
            ("Ctrl+Shift+Backspace", "Reset playback speed to 1.00x"),
            (
                "Ctrl+J",
                "Jump to a time typed as ss, mm:ss, or hh:mm:ss, or to a CUE title typed as t24",
            ),
            (
                "Transport > Continue Playback After Scrubbing",
                "Whether playback continues from the playhead after a scrub ends (checked by default)",
            ),
        ],
    ),
    (
        "Scrubbing and the playhead",
        &[
            (
                "Left or Right",
                "Scrub by the current step, 1 frame by default; the blip starts at the playhead and runs a little past it",
            ),
            ("Ctrl+Left or Ctrl+Right", "Scrub about one second"),
            (
                "- or =",
                "Zoom the scrub step in (slower) or out (faster), from 1 frame to 1 second",
            ),
            (
                "/",
                "Toggle loop segment scrub: each scrub move repeats one scrub step from the playhead until stopped, and turning it off stops a sounding loop at its start",
            ),
            ("Alt+Home or Alt+End", "Go to the start or end marker"),
            (
                "Ctrl+Home or Ctrl+End",
                "Go to the start or end of the file",
            ),
            (
                "Ctrl+Shift+J",
                "Report the playhead position and current title",
            ),
        ],
    ),
    (
        "Markers and the selection",
        &[
            ("[ or ]", "Set the start or end marker at the playhead"),
            (
                "Ctrl+Shift+Home or Ctrl+Shift+End",
                "Select between the playhead and the start or end of the file",
            ),
            (
                "Ctrl+[ or Ctrl+]",
                "Move the start of the selection backward or forward one scrub step",
            ),
            (
                "Alt+[ or Alt+]",
                "Move the end of the selection backward or forward one scrub step",
            ),
            (
                "Home or End",
                "Go to the start or end of the selection; without one, a spoken message says so instead of moving",
            ),
            ("Escape", "Clear time selection (Edit menu)"),
            ("Ctrl+A", "Mark the entire timeline"),
            ("Ctrl+Shift+Space", "Report the time selection"),
        ],
    ),
    (
        "CUE titles",
        &[
            (
                "Ctrl+Shift+N or S",
                "Add a cue point at the playhead, the way S splits items in Reaper; the name may carry $file, which stands for the file the audio at the cue point came from",
            ),
            (
                "Ctrl+Shift+R",
                "Rename the cue point that contains the playhead",
            ),
            (
                "Ctrl+Shift+D",
                "Delete the cue point that contains the playhead",
            ),
            ("Ctrl+Shift+M", "Move the nearest cue point to the playhead"),
            (
                "Ctrl+Shift+B or Ctrl+Shift+F",
                "Shift every cue point back or forward one second",
            ),
            (
                "Ctrl+Shift+Left or Ctrl+Shift+Right",
                "Go to the previous or next CUE title",
            ),
            (
                "Ctrl+Shift+T",
                "Go to a CUE title by number, t number, or part of its name",
            ),
            (
                "Titles > Read Title List",
                "Show every CUE title start and derived length",
            ),
            (
                "Ctrl+Shift+E",
                "Write each CUE title's audio as its own numbered file in a chosen folder",
            ),
            (
                "Titles > Announce Titles While Playing",
                "Speak each title as playback enters it",
            ),
        ],
    ),
    (
        "Editing",
        &[
            (
                "Ctrl+X, Ctrl+C, Ctrl+V",
                "Cut, copy, or paste audio; paste inserts at the playhead or replaces the marked range, asking first when that range is long",
            ),
            ("Ctrl+Z or Ctrl+Y", "Undo or redo"),
            ("Ctrl+D", "Duplicate the marked range after itself"),
            ("Insert", "Insert another audio file at the playhead"),
            ("Delete", "Delete the marked range and close the gap"),
            ("Edit > Crop to Selection", "Keep only the marked range"),
            (
                "File > Save Selection As...",
                "Export the marked range without changing the timeline",
            ),
        ],
    ),
    (
        "File and windows",
        &[
            ("Ctrl+O", "Open audio files"),
            ("Ctrl+S", "Save the edited audio"),
            ("Ctrl+Shift+S", "Choose a new output path"),
            ("Ctrl+I", "Analyze the source MP3 without modifying it"),
            ("Ctrl+W", "Close the window"),
            ("F6", "Open the timeline status"),
            (
                "F1 or Help > Keyboard Shortcuts",
                "Show this list as a reviewable document with Save Report",
            ),
        ],
    ),
];

/// The hotkeys document: every shortcut with its action, grouped by what it
/// drives, as plain text a screen reader can browse line by line and the
/// report window can save.
fn hotkeys_document() -> String {
    let mut text = String::from(
        "DirectCut RS hotkeys\r\n\
         Ctrl+Shift+J reports the playhead, \
         and F6 opens the full timeline status. \
         Punctuation shortcuts such as [ and - name the key at the US-layout position; \
         on another keyboard layout, press the key that sits there.\r\n\r\n",
    );
    for &(section, entries) in HOTKEY_SECTIONS {
        text.push_str(section);
        text.push_str("\r\n\r\n");
        let width = entries
            .iter()
            .map(|(key, _)| key.len())
            .max()
            .unwrap_or(0)
            .min(34);
        for &(key, action) in entries {
            text.push_str(&format!("{key:<width$}  {action}\r\n"));
        }
        text.push_str("\r\n");
    }
    text
}

/// A read-only, selectable report window with a plain-text save command.
/// When it closes, keyboard focus goes back to `parent` — the window the
/// report was opened from — immediately and again from the event loop,
/// because closing a window hands activation around asynchronously.
fn show_report(
    parent: Window,
    title: &str,
    note_text: &str,
    save_title: &str,
    suggested: &str,
    text: String,
) {
    let window = Window::new(title);
    let column = VBox::new(window);
    column.set_padding(12);
    column.set_spacing(8);
    let note = Label::new(column, note_text);
    let area = TextArea::new(column);
    area.set_a11y_name("Report");
    area.set_read_only(true);
    area.set_min_size(760, 460);
    area.set_expand(1.0);
    area.set_text(&text);
    // The report view is selectable, not editable; Tab must keep cycling.
    editkeys::allow_tab_to_escape(&area);
    let buttons = HBox::new(column);
    buttons.set_spacing(8);
    let save = Button::new(buttons, "&Save Report...");
    let close = Button::new(buttons, "&Close");
    save.on_click({
        let text = text.clone();
        let suggested = suggested.to_string();
        let save_title = save_title.to_string();
        move || {
            let Some(path) = FileDialog::new()
                .title(&save_title)
                .filter("Text files", &["txt"])
                .file_name(&suggested)
                .save(Some(window))
            else {
                return;
            };
            match fs::write(&path, text.as_bytes()) {
                Ok(()) => note.set_text(&format!("Saved report to {}.", name(&path))),
                Err(error) => {
                    show_error(window, &format!("Could not save the report. {error}"));
                }
            }
        }
    });
    close.on_click(move || window.close());
    window.on_close(move || {
        focus::settle(&parent);
        true
    });
    window.set_size(820, 560);
    window.show();
    area.focus();
}

fn create(path: PathBuf, opened: Opened, session: Session, open_document: OpenDocument) {
    let Opened {
        timeline,
        combined,
        mixed_bitrates: _,
        sources,
        protected_sources,
        cue,
        cue_entries,
        cue_error,
    } = opened;
    let window = Window::new("DirectCut RS");
    let column = VBox::new(window);
    column.set_padding(12);
    column.set_spacing(8);
    let read_status = Button::new(column, "Timeline status (F6)");
    let strip = Label::new(column, "Timeline");
    strip.set_min_size(0, 24);
    let timeline_strip = timeline_control::Timeline::attach(&strip);
    // Static text keeps the status visible without making it a focus target.
    // F6 opens the full readable status.
    let status = Label::new(column, "");
    status.set_min_size(480, 125);
    let bar = MenuBar::new(window);
    let recovery = report::summary(&timeline);
    let format = timeline.info;
    let frames = timeline.frames;
    let titles = cue_titles(cue_entries, format, frames.len());
    let name = format.name();
    let activity = if combined {
        format!(
            "Combined {} files into one unsaved {name} timeline, {} long, with {} cue point(s).",
            protected_sources.len(),
            time_text(format, frames.len()),
            titles.len()
        )
    } else if let Some(error) = cue_error {
        format!("Opened {name}, but its CUE sheet could not be read. {error}")
    } else if cue.is_some() {
        format!("Opened {name} with {} CUE title(s).", titles.len())
    } else {
        format!("Opened {name}.")
    };
    let playback_defaults = session.settings.borrow().playback.clone();
    let editor = Rc::new(RefCell::new(Editor {
        combined,
        protected_sources,
        window,
        status,
        activity,
        recovery,
        path,
        cue,
        destination: None,
        saved_cues: Vec::new(),
        format,
        edit: Edit {
            frames,
            titles,
            sources,
            cursor: 0,
            start: None,
            end: None,
            revision: u64::from(combined),
        },
        title_anchor: None,
        undo: Vec::new(),
        redo: Vec::new(),
        next_revision: if combined { 2 } else { 1 },
        saved_revision: 0,
        playback: None,
        output: None,
        timeline: timeline_strip,
        freeze_status: false,
        device: playback_defaults.device,
        speed: saved_speed(playback_defaults.speed),
        scrub_step: playback_defaults
            .scrub_step
            .clamp(1, frames_per_second(format)),
        scrub_loop: playback_defaults.scrub_loop,
        resume_after_scrub: playback_defaults.resume_after_scrub,
        announce_titles: false,
        last_title: None,
        device_items: Vec::new(),
        speed_items: Vec::new(),
        session,
        _open_document: open_document,
        save: None,
        save_selection: None,
        split: None,
        insert: None,
        analyze: None,
    }));
    let timer = Timer::every(75, {
        let editor = Rc::downgrade(&editor);
        move || {
            if let Some(editor) = editor.upgrade()
                && let Ok(mut editor) = editor.try_borrow_mut()
            {
                editor.poll();
            }
        }
    });
    {
        // The opening window's Exit closes this window through the same
        // checks as Ctrl+W, and other windows refuse to save over its source.
        let weak = Rc::downgrade(&editor);
        let state = editor.borrow();
        let sources = state.protected_sources.clone();
        let mut editors = state.session.editors.borrow_mut();
        editors.retain(|open| open.window.is_alive());
        editors.push(OpenEditor {
            window,
            sources,
            close: Rc::new(move || {
                let Some(editor) = weak.upgrade() else {
                    return true;
                };
                let close = can_close(&editor);
                if close {
                    timer.stop();
                    window.close();
                }
                close
            }),
        });
    }
    use Command::*;
    let add = |menu: Menu, label: &str, shortcut: &str, command: Command| {
        let item = MenuItem::new(menu, label);
        if !shortcut.is_empty() {
            item.set_accel(shortcut);
        }
        let editor = editor.clone();
        item.on_click(move || match command {
            Close => {
                if can_close(&editor) {
                    timer.stop();
                    window.close();
                }
            }
            Open => {
                let session = editor.borrow().session.clone();
                choose_files(window, &session);
            }
            _ => {
                let result = editor.borrow_mut().run(command);
                if let Err(error) = result {
                    show_error(window, &error.to_string());
                }
            }
        });
    };
    let file = Menu::new(bar, "&File");
    for &(label, shortcut, command) in &[
        ("&Open Audio...", "Ctrl+O", Open),
        ("&Save Edited Audio", "Ctrl+S", Save),
        ("Save Edited Audio &As...", "Ctrl+Shift+S", SaveAs),
        ("Save S&election As...", "", SaveSelection),
        ("Ana&lyze Source MP3...", "Ctrl+I", Analyze),
        ("&Close", "Ctrl+W", Close),
    ][..]
    {
        add(file, label, shortcut, command);
    }
    let edit = Menu::new(bar, "&Edit");
    for &(label, shortcut, command) in &[
        ("&Undo", "Ctrl+Z", Undo),
        ("&Redo", "Ctrl+Y", Redo),
        ("Cu&t", "Ctrl+X", Cut),
        ("&Copy", "Ctrl+C", Copy),
        ("&Paste", "Ctrl+V", Paste),
        ("Duplicate S&election", "Ctrl+D", Duplicate),
        ("&Insert Audio at Playhead...", "Insert", InsertFile),
        ("&Delete Selection", "Del", Delete),
        ("Crop to &Selection", "", Crop),
        ("Select &All", "Ctrl+A", SelectAll),
        ("Select to File Start", "Ctrl+Shift+Home", SelectToFileStart),
        ("Select to File End", "Ctrl+Shift+End", SelectToFileEnd),
        ("Clear Time Se&lection", "Esc", Clear),
    ][..]
    {
        add(edit, label, shortcut, command);
    }
    let navigate = Menu::new(bar, "&Navigate");
    for &(label, shortcut, command) in &[
        ("File &Start", "Ctrl+Home", Beginning),
        ("File &End", "Ctrl+End", End),
        ("&Previous Frame", "Left", Move(-1, false)),
        ("&Next Frame", "Right", Move(1, false)),
        ("&Back One Second", "Ctrl+Left", Move(-1, true)),
        ("&Forward One Second", "Ctrl+Right", Move(1, true)),
        ("Scrub Zoom &In", "-", ZoomIn),
        ("Scrub Zoom &Out", "=", ZoomOut),
        ("Repo&rt Position", "Ctrl+Shift+J", ReportPosition),
    ][..]
    {
        add(navigate, label, shortcut, command);
    }
    let scrub_loop_item = CheckMenuItem::new(navigate, "&Loop Segment Scrub");
    scrub_loop_item.set_checked(editor.borrow().scrub_loop);
    {
        let editor = editor.clone();
        scrub_loop_item.on_toggle(move |checked| {
            if let Err(error) = editor.borrow_mut().set_scrub_loop(checked) {
                show_error(window, &error.to_string());
            }
        });
    }
    scrub_loop_item.set_accel("/");
    let markers = Menu::new(bar, "&Markers");
    for &(label, shortcut, command) in &[
        ("Set Start &Marker", "[", StartMarker),
        ("Se&t End Marker", "]", EndMarker),
        (
            "Move Start of Selection &Backward",
            "Ctrl+[",
            SelectionStartBack,
        ),
        (
            "Move Start of Selection Forwar&d",
            "Ctrl+]",
            SelectionStartForward,
        ),
        ("Move End of Selection Back&ward", "Alt+[", SelectionEndBack),
        (
            "Move End of Selection &Forward",
            "Alt+]",
            SelectionEndForward,
        ),
        ("&Go to Start Marker", "Alt+Home", GoStart),
        ("Go to End Mar&ker", "Alt+End", GoEnd),
        ("Selection Start", "Home", SelectionHome),
        ("Selection End", "End", SelectionEnd),
        (
            "Report Time Sele&ction",
            "Ctrl+Shift+Space",
            ReportSelection,
        ),
    ][..]
    {
        add(markers, label, shortcut, command);
    }
    let titles = Menu::new(bar, "&Titles");
    for &(label, shortcut, command) in &[
        ("&Previous Title", "Ctrl+Shift+Left", PreviousTitle),
        ("&Next Title", "Ctrl+Shift+Right", NextTitle),
        ("&Go to Title...", "Ctrl+Shift+T", GoToTitle),
        ("&Read Title List", "", ReadTitles),
        ("&Split Audio at Cue Points...", "Ctrl+Shift+E", SplitTracks),
    ][..]
    {
        add(titles, label, shortcut, command);
    }
    MenuSeparator::new(titles);
    let cue_point = Menu::new(titles, "C&ue Point");
    for &(label, shortcut, command) in &[
        ("&New Cue Point at Playhead", "Ctrl+Shift+N", AddTitle),
        ("Add Cue Point at &Cursor", "S", AddTitle),
        ("&Rename Cue Point", "Ctrl+Shift+R", RenameTitle),
        ("&Delete Cue Point", "Ctrl+Shift+D", DeleteTitle),
        (
            "&Move Nearest Cue Point to Playhead",
            "Ctrl+Shift+M",
            MoveNearestTitle,
        ),
        (
            "Shift Cue Points &Back One Second",
            "Ctrl+Shift+B",
            ShiftTitlesBack,
        ),
        (
            "Shift Cue Points &Forward One Second",
            "Ctrl+Shift+F",
            ShiftTitlesForward,
        ),
    ][..]
    {
        add(cue_point, label, shortcut, command);
    }
    MenuSeparator::new(titles);
    let announce_titles = CheckMenuItem::new(titles, "&Announce Titles While Playing");
    {
        let editor = editor.clone();
        announce_titles.on_toggle(move |checked| {
            let mut editor = editor.borrow_mut();
            editor.announce_titles = checked;
            editor.last_title = None;
        });
    }
    let transport = Menu::new(bar, "Trans&port");
    add(transport, "Play / &Stop", "Space", PlayStop);
    add(transport, "&Pause / Resume", "Ctrl+Space", PausePlay);
    add(transport, "P&review Selection", "Shift+Space", Preview);
    let resume_item = CheckMenuItem::new(transport, "&Continue Playback After Scrubbing");
    resume_item.set_checked(editor.borrow().resume_after_scrub);
    {
        let editor = editor.clone();
        resume_item.on_toggle(move |checked| {
            let mut editor = editor.borrow_mut();
            editor.resume_after_scrub = checked;
            editor.store_settings(|saved, editor| {
                saved.resume_after_scrub = editor.resume_after_scrub
            });
            editor.activity = if checked {
                "Playback will continue from the playhead after a scrub ends.".into()
            } else {
                "Playback will stay stopped after a scrub ends.".into()
            };
            editor.speak(&editor.activity);
            editor.refresh();
        });
    }
    MenuSeparator::new(transport);
    add(transport, "&Jump to Time...", "Ctrl+J", JumpTo);
    MenuSeparator::new(transport);

    let device_menu = Menu::new(transport, "Playback &Device");
    let mut device_items = Vec::new();
    let default_device = CheckMenuItem::new(device_menu, "System &Default");
    default_device.set_checked(editor.borrow().device.is_none());
    {
        let editor = editor.clone();
        default_device.on_toggle(move |checked| {
            if checked {
                if let Err(error) = editor.borrow_mut().select_device(None) {
                    show_error(window, &error.to_string());
                }
            } else {
                let checked = editor.borrow().device.is_none();
                default_device.set_checked(checked);
            }
        });
    }
    device_items.push((None, default_device));
    for name in audio::output_devices() {
        let item = CheckMenuItem::new(device_menu, &name.replace('&', "&&"));
        item.set_checked(editor.borrow().device.as_deref() == Some(name.as_str()));
        {
            let editor = editor.clone();
            let name = name.clone();
            item.on_toggle(move |checked| {
                if checked {
                    if let Err(error) = editor.borrow_mut().select_device(Some(name.clone())) {
                        show_error(window, &error.to_string());
                    }
                } else {
                    let checked = editor.borrow().device.as_deref() == Some(name.as_str());
                    item.set_checked(checked);
                }
            });
        }
        device_items.push((Some(name), item));
    }

    let speed_menu = Menu::new(transport, "Playback Sp&eed");
    add(speed_menu, "&Increase Speed", "Shift+=", SpeedUp);
    add(speed_menu, "&Decrease Speed", "Shift+-", SpeedDown);
    add(
        speed_menu,
        "&Reset Speed",
        "Ctrl+Shift+Backspace",
        ResetSpeed,
    );
    MenuSeparator::new(speed_menu);
    let mut speed_items = Vec::new();
    for speed in speed_steps() {
        let item = CheckMenuItem::new(speed_menu, &format!("{speed:.2}x"));
        item.set_checked((editor.borrow().speed - speed).abs() < 0.001);
        {
            let editor = editor.clone();
            item.on_toggle(move |checked| {
                if checked {
                    editor.borrow_mut().set_speed(speed);
                } else {
                    item.set_checked((editor.borrow().speed - speed).abs() < 0.001);
                }
            });
        }
        speed_items.push((speed, item));
    }
    MenuSeparator::new(transport);
    add(transport, "Read Timeline St&atus", "F6", Status);
    read_status.on_click({
        let editor = editor.clone();
        move || {
            let result = editor.borrow_mut().run(Status);
            if let Err(error) = result {
                show_error(window, &error.to_string());
            }
        }
    });
    let help_menu = Menu::new(bar, "&Help");
    add(help_menu, "&Keyboard Shortcuts", "F1", Help);
    {
        let mut editor = editor.borrow_mut();
        editor.device_items = device_items;
        editor.speed_items = speed_items;
    }
    window.on_close({
        let editor = editor.clone();
        move || {
            let close = can_close(&editor);
            if close {
                timer.stop();
            }
            close
        }
    });
    editor.borrow_mut().refresh();
    window.set_size(570, 230);
    window.show();
    // A native child gives screen readers a focus target with no text caret.
    read_status.focus();
    if combined {
        let editor = editor.borrow();
        editor.speak(&editor.activity);
    }
}

/// Whether the window may close now. Unsaved edits are offered a save first:
/// Yes saves (to the remembered destination, or asks for one) and closes
/// only when the save completed; No discards; Cancel keeps the window.
fn can_close(editor: &RefCell<Editor>) -> bool {
    // A window busy in one of its own dialogs cannot be asked from outside
    // (the opening window's Exit); the dialog it shows comes first.
    let Ok(mut state) = editor.try_borrow_mut() else {
        return false;
    };
    let (window, busy, message, dirty, title) = {
        let editor = &mut *state;
        editor.poll_save();
        let message = if editor.insert.is_some() {
            "Audio is being read for insertion. Close this window after it finishes."
        } else {
            "Audio is being saved. Close this window after it finishes."
        };
        (
            editor.window,
            editor.save.is_some()
                || editor.save_selection.is_some()
                || editor.split.is_some()
                || editor.insert.is_some(),
            message,
            editor.dirty(),
            name(editor.destination.as_deref().unwrap_or(&editor.path)),
        )
    };
    drop(state);
    if busy {
        show_error(window, message);
        return false;
    }
    if !dirty {
        return true;
    }
    let focus = focus::capture(window);
    let answer = message_box(
        Some(window),
        MessageKind::Warning,
        Buttons::YesNoCancel,
        "Save edits?",
        &format!(
            "{title} has unsaved edits. Save them before closing?\r\n\r\nYes saves, No discards the edits, and Cancel keeps the window open."
        ),
    );
    focus::restore(focus, &window);
    match answer {
        Answer::No => true,
        Answer::Yes => {
            let Ok(mut state) = editor.try_borrow_mut() else {
                return false;
            };
            if let Err(error) = state.save(false) {
                drop(state);
                show_error(window, &error.to_string());
                return false;
            }
            // A cancelled file dialog, a failed save, or a CUE sheet that
            // could not be written all leave the edits unsaved, and the
            // window stays open with the reason in its status.
            state.save.is_none() && !state.dirty()
        }
        _ => false,
    }
}

impl Editor {
    fn dirty(&self) -> bool {
        self.edit.revision != self.saved_revision
    }

    fn position(&self) -> usize {
        self.playback
            .as_ref()
            .map_or(self.edit.cursor, |p| p.position(self.format))
            .min(self.edit.frames.len())
    }

    fn status_text(&self) -> String {
        let time = |frame| time_text(self.format, frame);
        let marker = |frame: Option<usize>| frame.map_or("unset".into(), time);
        let state = match &self.playback {
            Some(p) if p.sink.is_paused() => "Paused",
            Some(p) if p.looped() => "Scrub loop",
            Some(_) => "Playing",
            None => "Stopped",
        };
        let looping = self.playback.as_ref().is_some_and(|p| p.looped());
        let transport = if looping || (self.speed - 1.0).abs() < 0.001 {
            state.to_string()
        } else {
            format!("{state} at {:.2}x speed", self.speed)
        };
        let titles = if self.edit.titles.is_empty() {
            "No CUE titles.".to_string()
        } else {
            match self.title_at(self.position()) {
                Some(index) => {
                    let marker = &self.edit.titles[index];
                    let end = self
                        .edit
                        .titles
                        .get(index + 1)
                        .map_or(self.edit.frames.len(), |next| next.frame);
                    format!(
                        "Title {} of {}: {}. Length {}.",
                        index + 1,
                        self.edit.titles.len(),
                        expanded_title(&marker.title, &self.edit.sources, marker.frame),
                        time(end.saturating_sub(marker.frame))
                    )
                }
                None => format!("Before title 1 of {}.", self.edit.titles.len()),
            }
        };
        let capabilities = self.format.disclosure();
        // The average transport bitrate, so a mixed-rate timeline can be
        // checked on the file itself; a VBR stream shows its average.
        let bitrate = codec::average_kbps(self.format, &self.edit.frames)
            .map(|kbps| format!(", about {:.0} kbps", kbps))
            .unwrap_or_default();
        format!(
            "{transport}. Position {} of {}. Scrub step {}.\r\nStart marker {}. End marker {}.\r\n{titles}\r\n{capabilities}\r\n{} Hz, {} {}{}. One timeline: paste inserts at the playhead and Delete closes the gap. {}\r\n{}{}{}",
            time(self.position()),
            time(self.edit.frames.len()),
            scrub_text(self.scrub_step, self.format),
            marker(self.edit.start),
            marker(self.edit.end),
            self.format.rate(),
            self.format.channels(),
            if self.format.channels() == 1 {
                "channel"
            } else {
                "channels"
            },
            bitrate,
            if self.dirty() { "Unsaved edits." } else { "" },
            self.activity,
            if self.recovery.is_some() { "\r\n" } else { "" },
            self.recovery.as_deref().unwrap_or(""),
        )
    }

    fn speak(&self, text: &str) {
        announce::announce(text);
    }

    fn refresh(&mut self) {
        self.refresh_with(false);
    }

    /// Push the timeline facts and, normally, the status text and window
    /// title. `during_playback` marks the per-tick playback refresh: while
    /// a scrub is sounding (`freeze_status` was set by the scrub), the text
    /// stays untouched and the freeze stays set, so the strip's playhead
    /// moves without a focused screen reader announcing character changes.
    /// The first refresh after the scrub ends — a command, or the snippet's
    /// end — skips the rewrite once and clears the freeze, exactly as this
    /// behaved before the per-tick refresh existed.
    fn refresh_with(&mut self, during_playback: bool) {
        self.timeline.update(
            self.edit.frames.len(),
            self.position(),
            self.edit.start,
            self.edit.end,
            self.edit.titles.iter().map(|marker| marker.frame).collect(),
        );
        if self.freeze_status {
            // A scrub moved the playhead: the strip shows the new position,
            // and rewriting the status text here made a focused screen
            // reader announce its character changes per keypress. The text
            // refreshes on the next command or when the snippet ends, and
            // Ctrl+Shift+J reports the position on demand.
            if !during_playback {
                self.freeze_status = false;
            }
        } else {
            let status = self.status_text();
            if self.status.text() != status {
                self.status.set_text(&status);
            }
        }
        let title = format!(
            "{}{} - DirectCut RS",
            name(self.destination.as_deref().unwrap_or(&self.path)),
            if self.dirty() { " *" } else { "" },
        );
        if title != self.window.title() {
            self.window.set_title(&title);
        }
    }

    fn poll_save(&mut self) {
        if let Some(save) = &self.save {
            match save.try_recv() {
                Ok((path, revision, result)) => {
                    self.save = None;
                    match result {
                        Ok(outcome) => {
                            let message = saved_message(&path, &outcome);
                            self.activity = message.clone();
                            self.destination = Some(path);
                            // A CUE write failure is not a successful save:
                            // title markers may exist only in memory, so the
                            // document stays dirty and closing still asks.
                            if outcome.cue_error.is_none() {
                                self.saved_revision = revision;
                            }
                            self.remember_cue_outcome(&outcome);
                            self.speak(&message);
                        }
                        Err(error) => {
                            self.activity = format!("Save failed. {error}");
                            let window = self.window;
                            let message = self.activity.clone();
                            App::post(move || {
                                if window.is_alive() {
                                    show_error(window, &message);
                                }
                            });
                        }
                    }
                    self.refresh();
                }
                Err(TryRecvError::Disconnected) => {
                    self.save = None;
                    self.activity = "Save failed. The export worker stopped.".into();
                    self.refresh();
                }
                Err(TryRecvError::Empty) => {}
            }
        }
    }

    fn poll_save_selection(&mut self) {
        if let Some(selection) = &self.save_selection {
            match selection.try_recv() {
                Ok((path, result)) => {
                    self.save_selection = None;
                    match result {
                        Ok(outcome) => {
                            let message = format!(
                                "Saved the selection to {}.{}",
                                name(&path),
                                cue_message(&outcome)
                            );
                            self.activity = message.clone();
                            self.speak(&message);
                            self.remember_cue_outcome(&outcome);
                        }
                        Err(error) => {
                            self.activity = format!("Selection save failed. {error}");
                            let window = self.window;
                            let message = self.activity.clone();
                            App::post(move || {
                                if window.is_alive() {
                                    show_error(window, &message);
                                }
                            });
                        }
                    }
                    self.refresh();
                }
                Err(TryRecvError::Disconnected) => {
                    self.save_selection = None;
                    self.activity = "Selection save failed. The export worker stopped.".into();
                    self.refresh();
                }
                Err(TryRecvError::Empty) => {}
            }
        }
    }

    fn poll(&mut self) {
        let ended = self.playback.as_ref().is_some_and(|p| p.sink.empty());
        if ended {
            let position = self.position();
            let (error, snippet, resume) = {
                let p = self.playback.as_ref().unwrap();
                (p.error.lock().unwrap().take(), p.snippet, p.resume)
            };
            self.playback = None;
            if let Some(error) = error {
                self.edit.cursor = position;
                self.activity = format!("Playback stopped. {error}");
            } else if !snippet {
                // Normal playback ran to the end; bounded playback such as a
                // scrub snippet or a selection preview keeps the playhead.
                self.edit.cursor = self.edit.frames.len();
            } else if resume {
                // A scrub interrupted continuous playback: resume it from the
                // playhead the scrub left behind. If resuming fails, report it
                // and leave the transport stopped.
                if let Err(error) = self.play() {
                    self.activity = format!("Playback did not resume. {error}");
                }
            }
            self.refresh();
        }
        if self.announce_titles
            && self
                .playback
                .as_ref()
                .is_some_and(|p| !p.snippet && !p.sink.is_paused())
        {
            let position = self.position();
            let index = title_at_frame(&self.edit.titles, position);
            if index != self.last_title {
                self.last_title = index;
                if let Some(index) = index {
                    let marker = &self.edit.titles[index];
                    let message = format!(
                        "Title {} of {}: {}.",
                        index + 1,
                        self.edit.titles.len(),
                        expanded_title(&marker.title, &self.edit.sources, marker.frame)
                    );
                    self.activity = message.clone();
                    self.speak(&message);
                }
            }
        } else if self.playback.is_none() {
            self.last_title = None;
        }
        self.poll_save();
        self.poll_save_selection();
        if let Some(split) = &self.split {
            match split.try_recv() {
                Ok(message) => {
                    self.split = None;
                    let written = message
                        .outcomes
                        .iter()
                        .filter(|outcome| outcome.result.is_ok())
                        .count();
                    self.activity = if written == message.outcomes.len() {
                        format!(
                            "Split into {written} file(s) in {}. The report window lists each one.",
                            message.folder.display()
                        )
                    } else {
                        format!(
                            "Split wrote {written} of {} file(s); the report window lists what happened.",
                            message.outcomes.len()
                        )
                    };
                    self.speak(&self.activity);
                    let report = split_report_text(&message, self.format);
                    let title = format!("Split report - {}", name(&message.source));
                    show_report(
                        self.window,
                        &title,
                        "Every split output with its source title and exact time range. Files that could not be written show why. Save Report writes this list as a text file.",
                        "Save split report",
                        &report::suggested_name(&message.source, "split"),
                        report,
                    );
                }
                Err(TryRecvError::Disconnected) => {
                    self.split = None;
                    self.activity = "Split failed. The export worker stopped.".into();
                }
                Err(TryRecvError::Empty) => {}
            }
            self.refresh();
        }
        if let Some(insert) = &self.insert {
            match insert.try_recv() {
                Ok(insertion) => {
                    self.insert = None;
                    // An edit while the file was being read moved the
                    // timeline; the captured position no longer means what it
                    // did, so the insertion is refused rather than landing
                    // somewhere else.
                    if insertion.revision != self.edit.revision {
                        self.activity = format!(
                            "The timeline changed while {} was being read, so the insertion was cancelled. Try again.",
                            name(&insertion.path)
                        );
                        let window = self.window;
                        let message = self.activity.clone();
                        App::post(move || {
                            if window.is_alive() {
                                show_error(window, &message);
                            }
                        });
                    } else {
                        match insertion.result {
                            Ok(timeline) => {
                                if let Err(error) = check_splice_format(self.format, timeline.info)
                                {
                                    self.activity = format!(
                                        "Could not insert {}. {error}",
                                        name(&insertion.path)
                                    );
                                    let window = self.window;
                                    let message = self.activity.clone();
                                    App::post(move || {
                                        if window.is_alive() {
                                            show_error(window, &message);
                                        }
                                    });
                                } else if self.mixing_bitrates(&timeline.frames) {
                                    // The user read the bitrate warning and
                                    // chose not to combine. Nothing changed.
                                    self.activity = "The insertion was cancelled.".into();
                                    let message = self.activity.clone();
                                    self.speak(&message);
                                } else {
                                    let count = timeline.frames.len();
                                    let gaps = timeline.has_gaps();
                                    let position = insertion.position.min(self.edit.frames.len());
                                    let file = source_identity(&insertion.path);
                                    let same_before = source_at(&self.edit.sources, position)
                                        .is_some_and(|source| source == file);
                                    self.replace(position..position, timeline.frames, &[(0, file)]);
                                    let mut lead = format!(
                                        "Inserted {} frames ({}) from {} at {}. The timeline is now {} long.",
                                        count,
                                        time_text(self.format, count),
                                        name(&insertion.path),
                                        time_text(self.format, position),
                                        time_text(self.format, self.edit.frames.len()),
                                    );
                                    if gaps {
                                        lead.push_str(" The source had gaps; retained frames were inserted without replacement audio.");
                                    }
                                    self.activity = self.after_combine(position, same_before, lead);
                                    let message = self.activity.clone();
                                    self.speak(&message);
                                }
                            }
                            Err(error) => {
                                self.activity =
                                    format!("Could not insert {}. {error}", name(&insertion.path));
                                let window = self.window;
                                let message = self.activity.clone();
                                App::post(move || {
                                    if window.is_alive() {
                                        show_error(window, &message);
                                    }
                                });
                            }
                        }
                    }
                    self.refresh();
                }
                Err(TryRecvError::Disconnected) => {
                    self.insert = None;
                    self.activity = "Insert failed. The import worker stopped.".into();
                    self.refresh();
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(analysis) = &self.analyze {
            match analysis.try_recv() {
                Ok(result) => {
                    self.analyze = None;
                    match result {
                        Ok(text) => {
                            self.activity =
                                "Analysis complete. The source file was not modified.".into();
                            let title = format!("Analysis - {}", name(&self.path));
                            show_report(
                                self.window,
                                &title,
                                "Read-only analysis. The source file was not modified.",
                                "Save analysis report",
                                &report::suggested_name(&self.path, "analysis"),
                                text,
                            );
                        }
                        Err(error) => {
                            self.activity = format!("Analysis failed. {error}");
                            let window = self.window;
                            let message = self.activity.clone();
                            App::post(move || {
                                if window.is_alive() {
                                    show_error(window, &message);
                                }
                            });
                        }
                    }
                    self.refresh();
                }
                Err(TryRecvError::Disconnected) => {
                    self.analyze = None;
                    self.activity = "Analysis failed. The analysis worker stopped.".into();
                    self.refresh();
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        // While anything is playing, the strip's playhead and the status
        // line track it, so the current time is on the status bar without a
        // command, and a title announcement shows as it is spoken. A
        // sounding scrub keeps holding the status text (the freeze the
        // scrub set), exactly as before.
        if self.playback.is_some() {
            self.refresh_with(true);
        }
    }

    fn stop_here(&mut self) {
        self.edit.cursor = self.position();
        self.playback = None;
    }

    /// Run `dialog` — any modal shown over this window — and re-establish
    /// keyboard focus where the window had it afterwards. When nothing in
    /// the window held focus, which is the normal case for a command from
    /// a menu, the window itself is focused; its keys are accelerators and
    /// work either way, and the screen reader is left on a quiet object
    /// rather than inside a text field.
    fn modal<R>(&self, dialog: impl FnOnce() -> R) -> R {
        let focus = focus::capture(self.window);
        let result = dialog();
        focus::restore(focus, &self.window);
        result
    }

    /// Whether combining `incoming` with the timeline would mix MP3
    /// transport bitrates, and the user chose not to after the warning.
    /// Insert and paste require the same format, so both sides are the same
    /// kind of stream; the comparison is the average bitrate at whole-kbps
    /// precision, and combining stays available on Yes because the result
    /// is not re-encoded either way.
    fn mixing_bitrates(&mut self, incoming: &Frames) -> bool {
        if self.format.kind() != codec::Kind::Mp3 {
            return false;
        }
        let current = codec::average_kbps(self.format, &self.edit.frames);
        let incoming = codec::average_kbps(self.format, incoming);
        if !bitrates_differ(current, incoming) {
            return false;
        }
        let answer = self.modal(|| {
            message_box(
                Some(self.window),
                MessageKind::Warning,
                Buttons::YesNo,
                "Combine different bitrates?",
                &format!(
                    "The open file is about {} and the audio being added is about {}.\r\n\r\nThe export may use variable bitrate (VBR) without re-encoding. Check whether your destination requires constant bitrate (CBR). Combine them anyway?",
                    kbps_text(current),
                    kbps_text(incoming),
                ),
            )
        });
        answer != Answer::Yes
    }

    /// Whether a paste that would replace the marked range should stop and
    /// ask first. See [`REPLACE_ASK_SECONDS`] and [`replace_needs_confirm`]
    /// for the line between asked and ordinary.
    fn replace_declined(&self, range: &std::ops::Range<usize>, incoming: usize) -> bool {
        if !replace_needs_confirm(range.len(), self.format) {
            return false;
        }
        if !self.session.settings.borrow().playback.confirm_long_paste {
            return false;
        }
        let message = format!(
            "Replace the marked range from {} to {} ({} of audio) with {} of clipboard audio?",
            time_text(self.format, range.start),
            time_text(self.format, range.end),
            time_text(self.format, range.len()),
            time_text(self.format, incoming)
        );
        let (confirmed, remember) =
            self.modal(|| crate::dialogs::confirm_paste(self.window, &message));
        if confirmed && remember {
            self.store_settings(|saved, _| saved.confirm_long_paste = false);
        }
        !confirmed
    }

    /// The consolidated result of a successful paste or insert: `lead`
    /// states what was added and where, and — when the timeline already has
    /// cue points, none sits exactly at the boundary, and the added audio
    /// came from a different file than what was there — the answer to
    /// whether a cue point should mark the file boundary. Combining dialog
    /// takes into a file without a sheet asks nothing, and the boundary of
    /// audio pasted at the very end has no track to name.
    fn after_combine(&mut self, boundary: usize, same_before: bool, lead: String) -> String {
        let total = self.edit.frames.len();
        let mut message = lead;
        if !same_before && boundary_ask_wanted(&self.edit.titles, boundary, total) {
            let answer = self.modal(|| {
                message_box(
                    Some(self.window),
                    MessageKind::Question,
                    Buttons::YesNo,
                    "Add a cue point at the file boundary?",
                    &format!(
                        "The boundary is at {}. A cue point there is named $file, which always shows the file the audio at it came from, so splitting or saving can mark where the pasted file begins. Add it?",
                        time_text(self.format, boundary),
                    ),
                )
            });
            if answer == Answer::Yes {
                self.record_title_edit();
                let index = insert_title(&mut self.edit.titles, boundary, FILE_TOKEN);
                let marker = &self.edit.titles[index];
                message.push_str(&format!(
                    " Cue point {} ({}) added at the boundary.",
                    index + 1,
                    expanded_title(&marker.title, &self.edit.sources, marker.frame),
                ));
            } else {
                message.push_str(" No cue point added at the boundary.");
            }
        }
        message
    }

    fn seek(&mut self, position: usize) -> Result<()> {
        // Any explicit seek cancels a title navigation anchor. Title jumps set
        // a new anchor after seeking.
        self.title_anchor = None;
        let playing = self.playback.as_ref().is_some_and(|p| !p.sink.is_paused());
        self.playback = None;
        self.edit.cursor = position.min(self.edit.frames.len());
        if playing && self.edit.cursor < self.edit.frames.len() {
            self.play()?;
        }
        Ok(())
    }

    /// Toggle loop segment scrub. While it is on, a scrub move repeats a
    /// window one scrub step long, starting at the playhead, until it is
    /// stopped — the zoom keys set that window's length. Turning it on while
    /// the transport is stopped starts a loop at once, so the change is
    /// audible immediately; turning it off stops a sounding loop and leaves
    /// the cursor at the loop's start.
    fn set_scrub_loop(&mut self, on: bool) -> Result<()> {
        if self.scrub_loop != on {
            self.scrub_loop = on;
            self.store_settings(|saved, editor| saved.scrub_loop = editor.scrub_loop);
            self.activity = if on {
                "Loop segment scrub on. Each scrub move repeats one scrub step from the playhead until you stop it.".into()
            } else {
                "Loop segment scrub off. Scrub moves play a one-shot snippet again.".into()
            };
            self.speak(&self.activity);
            if on {
                if self.playback.is_none() && self.edit.cursor < self.edit.frames.len() {
                    self.scrub(self.position())?;
                }
            } else if let Some(p) = &self.playback {
                // Turning the mode off stops a loop that is sounding and
                // leaves the cursor at its start. A paused loop keeps its
                // parked position, and continuous playback or a snippet
                // keeps going.
                if p.looped() && !p.sink.is_paused() {
                    let start = p.start;
                    self.playback = None;
                    self.edit.cursor = start;
                }
            }
            self.freeze_status = false;
        }
        self.refresh();
        Ok(())
    }

    /// Move the playhead and play a short snippet from the new position, the
    /// way a tape scrub sounds. The snippet begins exactly at the playhead and
    /// runs about a tenth of a second past it, at normal speed whatever the
    /// speed setting is, and the playhead stays where the move put it when the
    /// snippet ends. Continuous playback interrupted by a scrub resumes from
    /// the playhead once the snippet ends; a paused or stopped transport
    /// stays put, so a stopped scrub only sounds the snippet. With loop
    /// segment scrub on, the move instead repeats a window one scrub step
    /// long from the playhead until it is stopped.
    fn scrub(&mut self, position: usize) -> Result<()> {
        let total = self.edit.frames.len();
        let position = position.min(total);
        // A scrub that interrupts continuous playback — or an earlier scrub
        // already waiting to resume it — still counts as playing. A paused
        // or stopped transport, a selection preview, or a plain snippet does
        // not. Loop segment scrub never schedules a resume: the loop runs
        // until it is stopped, and Transport > Continue Playback After
        // Scrubbing can turn the resume off altogether.
        let resume = self.resume_after_scrub
            && !self.scrub_loop
            && self
                .playback
                .as_ref()
                .is_some_and(|p| p.resume || (!p.snippet && !p.sink.is_paused()));
        self.playback = None;
        self.edit.cursor = position;
        self.title_anchor = None;
        if position >= total {
            return Ok(());
        }
        self.ensure_output()?;
        let info = self.format;
        let frames = self.edit.frames.clone();
        let loop_scrub = self.scrub_loop;
        let step = self.scrub_step.min(total - position);
        let snap = scrub_snap_frames(self.format);
        let started = self.start_playback(|output| {
            if loop_scrub {
                // Repeat a window exactly one scrub step long, starting at
                // the playhead: the zoom keys set the window, so an exact
                // start is found by nudging until the wanted sound sits at
                // the beginning of the repeating window.
                output.start_loop(info, &frames, position, step)
            } else {
                output.start(info, &frames, position, 1.0, Some(snap))
            }
        });
        match started {
            Ok(mut scrub) => {
                scrub.resume = resume;
                self.playback = Some(scrub);
                self.freeze_status = true;
            }
            Err(error) => {
                self.playback = None;
                self.activity = format!(
                    "Scrubbing from {} produced no sound. {error}",
                    time_text(self.format, position)
                );
            }
        }
        Ok(())
    }

    /// Play exactly the marked range at the current speed, then leave the
    /// playhead at the range start for a replay or an edit.
    fn preview_selection(&mut self) -> Result<()> {
        let range = self.edit.selection()?;
        let end = range.end.min(self.edit.frames.len());
        let start = range.start.min(end);
        if start >= self.edit.frames.len() {
            return Err("The selection is past the end of the timeline.".into());
        }
        self.playback = None;
        self.edit.cursor = start;
        self.title_anchor = None;
        let info = self.format;
        let frames = self.edit.frames.clone();
        let speed = self.speed;
        let limit = end - start;
        match self.start_playback(|output| output.start(info, &frames, start, speed, Some(limit))) {
            Ok(preview) => self.playback = Some(preview),
            Err(error) => {
                self.playback = None;
                self.activity = format!("Preview produced no sound. {error}");
            }
        }
        Ok(())
    }

    /// Carry the app-wide choices (device, scrub zoom, speed) into
    /// `settings.toml` so the next session opens the same way.
    fn store_settings(&self, update: impl FnOnce(&mut settings::Playback, &Self)) {
        let mut settings = self.session.settings.borrow_mut();
        update(&mut settings.playback, self);
        if let Err(error) = crate::settings::store(&crate::paths::app_settings(), &settings) {
            let window = self.window;
            let message = format!("Could not save playback preferences: {error}");
            App::post(move || {
                if window.is_alive() {
                    show_error(window, &message);
                }
            });
        }
    }

    /// Open the shared output stream for the selected device, replacing it
    /// when the selection changes. Opened lazily, so a window that never
    /// plays touches no audio device.
    fn ensure_output(&mut self) -> Result<()> {
        let matches = self
            .output
            .as_ref()
            .is_some_and(|output| output.matches(self.device.as_deref()));
        if !matches {
            self.output = Some(audio::Output::open(self.device.as_deref())?);
        }
        Ok(())
    }

    /// Start playback through `start` on this window's output stream. When
    /// the start fails, the stream is reopened — a stream can die when a
    /// device is unplugged or its driver restarts — and the start is retried
    /// once before the failure is reported.
    fn start_playback(
        &mut self,
        start: impl Fn(&audio::Output) -> Result<Playback>,
    ) -> Result<Playback> {
        self.ensure_output()?;
        let attempted = {
            let output = self
                .output
                .as_ref()
                .expect("ensure_output opened an output");
            start(output)
        };
        if attempted.is_ok() {
            return attempted;
        }
        self.output = None;
        self.ensure_output()?;
        let output = self
            .output
            .as_ref()
            .expect("ensure_output opened an output");
        start(output)
    }

    fn play(&mut self) -> Result<()> {
        if self.edit.frames.is_empty() {
            return Err("The timeline is empty.".into());
        }
        if self.edit.cursor == self.edit.frames.len() {
            self.edit.cursor = 0;
        }
        let info = self.format;
        let frames = self.edit.frames.clone();
        let position = self.edit.cursor;
        let speed = self.speed;
        let playback =
            self.start_playback(|output| output.start(info, &frames, position, speed, None))?;
        self.playback = Some(playback);
        Ok(())
    }

    fn set_speed(&mut self, speed: f32) {
        self.speed = speed.clamp(SPEED_MIN, SPEED_MAX);
        if let Some(playback) = &self.playback {
            playback.set_speed(self.speed);
        }
        self.update_speed_checks();
        self.store_settings(|saved, editor| saved.speed = editor.speed);
        if (self.speed - 1.0).abs() < 0.001 {
            self.activity = "Playback speed 1.00x (normal pitch).".into();
        } else {
            self.activity = format!(
                "Playback speed {:.2}x. Speed changes pitch because this is vari-speed, not time stretch.",
                self.speed
            );
        }
        self.refresh();
    }

    fn change_speed(&mut self, delta: f32) {
        let speed = ((self.speed + delta) * 20.0).round() / 20.0;
        self.set_speed(speed);
    }

    fn select_device(&mut self, device: Option<String>) -> Result<()> {
        if self.device == device {
            self.update_device_checks();
            return Ok(());
        }
        let was_paused = self
            .playback
            .as_ref()
            .map(|playback| playback.sink.is_paused());
        let position = self.position();
        self.playback = None;
        self.device = device;
        self.store_settings(|saved, editor| saved.device = editor.device.clone());
        self.update_device_checks();
        self.edit.cursor = position.min(self.edit.frames.len());
        if let Some(paused) = was_paused
            && self.edit.cursor < self.edit.frames.len()
        {
            self.play()?;
            if paused && let Some(playback) = &self.playback {
                playback.sink.pause();
            }
        }
        self.activity = format!("Playback device: {}.", self.device_name());
        self.refresh();
        Ok(())
    }

    fn device_name(&self) -> &str {
        self.device.as_deref().unwrap_or("System Default")
    }

    fn update_device_checks(&self) {
        for (device, item) in &self.device_items {
            item.set_checked(device.as_deref() == self.device.as_deref());
        }
    }

    fn update_speed_checks(&self) {
        for (speed, item) in &self.speed_items {
            item.set_checked((self.speed - speed).abs() < 0.001);
        }
    }

    /// Replace `range` with `insert`, keeping the titles and the file
    /// sources exact through the splice. Every edit that moves frames funnels
    /// through here; `inserted_sources` is the pasted block's own source
    /// spans, relative to the block, so a cue point named `$file` knows
    /// which file the pasted audio came from.
    fn replace(
        &mut self,
        range: std::ops::Range<usize>,
        insert: Frames,
        inserted_sources: &[(usize, String)],
    ) {
        self.stop_here();
        self.title_anchor = None;
        if self.undo.len() == 32 {
            self.undo.remove(0);
        }
        self.undo.push(self.edit.clone());
        self.redo.clear();
        let start = range.start;
        let removed = range.len();
        let old_total = self.edit.frames.len();
        let inserted = insert.len();
        self.edit.frames.splice(range, insert);
        splice_titles(
            &mut self.edit.titles,
            start,
            start + removed,
            inserted,
            self.edit.frames.len(),
        );
        splice_spans(
            &mut self.edit.sources,
            old_total,
            start,
            start + removed,
            inserted_sources,
            inserted,
        );
        let end = start + inserted;
        self.edit.cursor = start;
        self.edit.start = (start != end).then_some(start);
        self.edit.end = (start != end).then_some(end);
        self.edit.revision = self.next_revision;
        self.next_revision += 1;
    }

    fn choose_audio_destination(&self, title: &str, suggested: &str) -> Result<Option<PathBuf>> {
        let Some(chosen) = self.modal(|| {
            let dialog = FileDialog::new()
                .title(title)
                .filter(&self.format.audio_label(), &[self.format.extension()])
                .file_name(suggested);
            let dialog = match self.path.parent() {
                Some(folder) => dialog.directory(&folder.to_string_lossy()),
                None => dialog,
            };
            dialog.save(Some(self.window))
        }) else {
            return Ok(None);
        };
        let path = audio_destination(&chosen, self.format);
        self.check_destination(&path)?;
        // The file dialog can only confirm replacement of the name it returned.
        if path != chosen {
            match fs::symlink_metadata(&path) {
                Ok(_) => {
                    let answer = self.modal(|| {
                        message_box(
                            Some(self.window),
                            MessageKind::Warning,
                            Buttons::OkCancel,
                            "Replace audio file?",
                            &format!(
                                "This format saves as .{}. A file named {} already exists. Replace it?",
                                self.format.extension(),
                                name(&path),
                            ),
                        )
                    });
                    if answer != Answer::Ok {
                        return Ok(None);
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(Some(path))
    }

    fn check_destination(&self, path: &Path) -> Result<()> {
        check_source_destination(path, &self.protected_sources)?;
        for open in self.session.editors.borrow().iter() {
            if open.window != self.window && open.window.is_alive() {
                check_source_destination(path, &open.sources)?;
            }
        }
        Ok(())
    }

    fn cue_snapshot(&self, path: &Path) -> Option<Vec<u8>> {
        let (_, expected) = self
            .saved_cues
            .iter()
            .find(|(saved, _)| same_path(saved, path))?;
        (fs::read(path).ok().as_ref() == Some(expected)).then(|| expected.clone())
    }

    fn remember_cue_outcome(&mut self, outcome: &ExportOutcome) {
        if let Some(removed) = &outcome.removed_cue {
            self.saved_cues
                .retain(|(saved, _)| !same_path(saved, removed));
        }
        if let Some((path, contents)) = &outcome.written_cue {
            self.saved_cues.retain(|(saved, _)| !same_path(saved, path));
            self.saved_cues.push((path.clone(), contents.clone()));
        }
    }

    fn cue_plan(
        &self,
        path: &Path,
        range: Option<std::ops::Range<usize>>,
    ) -> Option<(PathBuf, Vec<(f64, String)>)> {
        // Titles can come from a loaded CUE sheet or from cue points added
        // here; either way a timeline with titles saves with one.
        let (titles, sources, total) = match range {
            Some(range) => {
                let total = range.len();
                (
                    titles_in_range(&self.edit.titles, &range),
                    sources_in_range(&self.edit.sources, &range),
                    total,
                )
            }
            None => (
                self.edit.titles.clone(),
                self.edit.sources.clone(),
                self.edit.frames.len(),
            ),
        };
        let entries = cue_entries(&titles, &sources, self.format, total);
        (!entries.is_empty()).then(|| (path.with_extension("cue"), entries))
    }

    fn save(&mut self, choose_path: bool) -> Result<()> {
        if self.save.is_some() || self.save_selection.is_some() || self.split.is_some() {
            return Err("Audio is already being saved from this window.".into());
        }
        if self.edit.frames.is_empty() {
            return Err("The timeline is empty.".into());
        }
        let path = if choose_path || self.destination.is_none() {
            let suggested = format!(
                "{} - edited.{}",
                self.path
                    .file_stem()
                    .unwrap_or(self.path.as_os_str())
                    .to_string_lossy(),
                self.format.extension()
            );
            let Some(path) = self.choose_audio_destination("Save edited audio", &suggested)? else {
                return Ok(());
            };
            path
        } else if let Some(destination) = self.destination.clone() {
            self.check_destination(&destination)?;
            destination
        } else {
            return Err("Choose an output path for this save.".into());
        };
        let format = self.format;
        let frames = self.edit.frames.clone();
        // A CUE is expected when the source had one, or when titles were
        // added here to a file that had none.
        let cue_wanted = self.cue.is_some() || !self.edit.titles.is_empty();
        let cue = self.cue_plan(&path, None);
        // Without titles there is nothing to write into a CUE sheet. One this
        // window wrote earlier at this destination is obsolete and removed; a
        // foreign sheet is left in place and reported.
        let mut obsolete = None;
        let mut no_cue = None;
        if cue.is_none() {
            let existing = path.with_extension("cue");
            if let Some(expected) = self.cue_snapshot(&existing) {
                obsolete = Some((existing, expected));
                no_cue = Some(NoCue::Note("No title markers remain.".into()));
            } else if existing.exists() {
                let message = format!(
                    "The existing CUE sheet {} was left in place, so reopening this file will show its markers.",
                    name(&existing)
                );
                let previously_saved_here = self
                    .saved_cues
                    .iter()
                    .any(|(saved, _)| same_path(saved, &existing));
                no_cue = Some(if cue_wanted || previously_saved_here {
                    NoCue::LeftInPlace(message)
                } else {
                    NoCue::Note(message)
                });
            } else if cue_wanted {
                no_cue = Some(NoCue::Note(
                    "No CUE sheet was written: no title markers remain.".into(),
                ));
            }
        }
        // A CUE sheet at the destination that this window did not write is
        // replaced only with the user's explicit confirmation.
        let mut expected_cue = None;
        if cue.is_some() {
            let cue_path = path.with_extension("cue");
            expected_cue = self.cue_snapshot(&cue_path);
            if expected_cue.is_none() && cue_path.exists() {
                let existing = fs::read(&cue_path)?;
                let answer = self.modal(|| {
                    message_box(
                        Some(self.window),
                        MessageKind::Warning,
                        Buttons::OkCancel,
                        "Replace CUE sheet?",
                        &format!(
                            "A CUE sheet named {} already exists. Replace it with the sheet for this save?",
                            name(&cue_path)
                        ),
                    )
                });
                if answer != Answer::Ok {
                    self.activity = "Save cancelled.".into();
                    self.refresh();
                    return Ok(());
                }
                expected_cue = Some(existing);
            }
        }
        let revision = self.edit.revision;
        let (sender, receiver) = mpsc::channel();
        let progress = Arc::new(SaveProgress::default());
        let worker_progress = Arc::clone(&progress);
        let worker = std::thread::Builder::new()
            .name("Audio export".into())
            .spawn(move || {
                let result = export_with_cue(
                    &path,
                    format,
                    frames,
                    cue,
                    no_cue,
                    obsolete,
                    expected_cue,
                    &worker_progress,
                );
                let _ = sender.send((path, revision, result));
            })?;
        self.save = Some(receiver);
        self.activity = "Validating and saving audio...".into();
        self.modal(|| crate::dialogs::save_progress(self.window, &progress, &worker));
        self.poll_save();
        Ok(())
    }

    fn save_selection(&mut self) -> Result<()> {
        if self.save.is_some() || self.save_selection.is_some() || self.split.is_some() {
            return Err("Audio is already being saved from this window.".into());
        }
        let range = self.edit.selection()?;
        let suggested = format!(
            "{} - selection.{}",
            self.path
                .file_stem()
                .unwrap_or(self.path.as_os_str())
                .to_string_lossy(),
            self.format.extension()
        );
        let Some(path) = self.choose_audio_destination("Save selection as audio", &suggested)?
        else {
            return Ok(());
        };
        let format = self.format;
        let frames = self.edit.frames[range.clone()].to_vec();
        // Same rule as a full save: a CUE is expected when the source had one,
        // or when the marked range contains cue points added here.
        let cue_wanted =
            self.cue.is_some() || !titles_in_range(&self.edit.titles, &range).is_empty();
        let cue = self.cue_plan(&path, Some(range));
        let existing = path.with_extension("cue");
        let obsolete = cue
            .is_none()
            .then(|| self.cue_snapshot(&existing))
            .flatten()
            .map(|expected| (existing.clone(), expected));
        let no_cue = if cue.is_none() && obsolete.is_none() && existing.exists() {
            Some(NoCue::LeftInPlace(format!(
                "The existing CUE sheet {} was left in place, so reopening this file will show its markers.",
                name(&existing)
            )))
        } else if cue.is_none() && (cue_wanted || obsolete.is_some()) {
            Some(NoCue::Note(
                "No CUE sheet was written: the marked range contains no cue points.".into(),
            ))
        } else {
            None
        };
        // Same rule as a full save: a CUE sheet at the destination that this
        // window did not write is replaced only with explicit confirmation.
        let mut expected_cue = None;
        if cue.is_some() {
            let cue_path = path.with_extension("cue");
            expected_cue = self.cue_snapshot(&cue_path);
            if expected_cue.is_none() && cue_path.exists() {
                let existing = fs::read(&cue_path)?;
                let answer = self.modal(|| {
                    message_box(
                        Some(self.window),
                        MessageKind::Warning,
                        Buttons::OkCancel,
                        "Replace CUE sheet?",
                        &format!(
                            "A CUE sheet named {} already exists. Replace it with the sheet for this save?",
                            name(&cue_path)
                        ),
                    )
                });
                if answer != Answer::Ok {
                    self.activity = "Save cancelled.".into();
                    self.refresh();
                    return Ok(());
                }
                expected_cue = Some(existing);
            }
        }
        let (sender, receiver) = mpsc::channel();
        let progress = Arc::new(SaveProgress::default());
        let worker_progress = Arc::clone(&progress);
        let worker = std::thread::Builder::new()
            .name("Selection export".into())
            .spawn(move || {
                let result = export_with_cue(
                    &path,
                    format,
                    frames,
                    cue,
                    no_cue,
                    obsolete,
                    expected_cue,
                    &worker_progress,
                );
                let _ = sender.send((path, result));
            })?;
        self.save_selection = Some(receiver);
        self.activity = "Validating and saving the selection...".into();
        self.modal(|| crate::dialogs::save_progress(self.window, &progress, &worker));
        self.poll_save_selection();
        Ok(())
    }

    fn insert_file(&mut self) -> Result<()> {
        if self.insert.is_some() {
            return Err("Audio is already being read for insertion.".into());
        }
        let Some(path) = self.modal(|| {
            FileDialog::new()
                .title("Insert audio at the playhead")
                .filter("Audio", &["mp3", "mp2", "aac"])
                .open(Some(self.window))
        }) else {
            return Ok(());
        };
        self.stop_here();
        let position = self.position();
        let revision = self.edit.revision;
        let input = path.clone();
        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("Audio insert".into())
            .spawn(move || {
                let result: Result<Timeline> = fs::read(&input)
                    .map_err(Into::into)
                    .and_then(|bytes| codec::open(&bytes));
                let _ = sender.send(Insertion {
                    path: input,
                    revision,
                    position,
                    result,
                });
            })?;
        self.insert = Some(receiver);
        self.activity = format!("Reading {} for insertion...", name(&path));
        let message = self.activity.clone();
        self.speak(&message);
        Ok(())
    }

    fn duplicate(&mut self) -> Result<()> {
        let range = self.edit.selection()?;
        let copy = self.edit.frames[range.clone()].to_vec();
        let sources = sources_in_range(&self.edit.sources, &range);
        let count = copy.len();
        self.replace(range.end..range.end, copy, &sources);
        self.activity = format!("Duplicated {count} frames after the selection.");
        Ok(())
    }

    /// Export every CUE title's audio as its own file in a chosen folder.
    /// Names are the track number and the cue point's name; an existing file
    /// is never replaced: the name is claimed atomically just before the
    /// validated audio commits, and a lost claim moves to the next free
    /// numbered sibling.
    fn split_tracks(&mut self) -> Result<()> {
        if self.save.is_some() || self.save_selection.is_some() || self.split.is_some() {
            return Err("Audio is already being saved from this window.".into());
        }
        if self.edit.frames.is_empty() {
            return Err("The timeline is empty.".into());
        }
        if self.edit.titles.is_empty() {
            return Err("This file has no CUE titles to split at.".into());
        }
        if let Some(first) = self.edit.titles.first().filter(|cue| cue.frame > 0)
            && !crate::dialogs::confirm_split(
                self.window,
                &format!(
                    "The first cue point is at {}. Audio before it won't be included in the split files. Continue?",
                    time_text(self.format, first.frame)
                ),
            )
        {
            return Ok(());
        }
        let Some(folder) = self.modal(|| {
            FileDialog::new()
                .title("Choose a folder for the split files")
                .pick_folder(Some(self.window))
        }) else {
            return Ok(());
        };
        let ranges = split_ranges(&self.edit.titles, self.edit.frames.len());
        if ranges.is_empty() {
            return Err("No cue point lies inside the audio, so there is nothing to split.".into());
        }
        let mut files = Vec::with_capacity(ranges.len());
        for (index, range) in ranges.iter().enumerate() {
            // The track name uses the cue point's shown name, so a name
            // carrying $file is written as the file its audio came from.
            let marker = &self.edit.titles[index];
            let title = expanded_title(&marker.title, &self.edit.sources, marker.frame);
            let suggested = folder.join(format!(
                "{:02} {}.{}",
                index + 1,
                safe_name(&title, UNTITLED),
                self.format.extension()
            ));
            files.push((suggested, index + 1, title, range.clone()));
        }
        let count = files.len();
        let format = self.format;
        let source = self.path.clone();
        let combined = self.combined;
        // Timeline frames are shared behind Arcs, so the worker clones the
        // handle list for free.
        let frames = self.edit.frames.clone();
        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("Track split".into())
            .spawn(move || {
                let mut outcomes = Vec::with_capacity(files.len());
                for (suggested, number, title, range) in files {
                    let result = export_split_file(
                        suggested.clone(),
                        format,
                        frames[range.clone()].to_vec(),
                    );
                    outcomes.push(SplitOutcome {
                        suggested,
                        number,
                        title,
                        range,
                        result,
                    });
                }
                let _ = sender.send(SplitMessage {
                    combined,
                    source,
                    folder,
                    outcomes,
                });
            })?;
        self.split = Some(receiver);
        self.activity = format!("Splitting into {count} file(s)...");
        self.refresh();
        Ok(())
    }

    fn crop(&mut self) -> Result<()> {
        let total = self.edit.frames.len();
        let range = self.edit.selection()?;
        if range.start == 0 && range.end == total {
            self.activity = "The selection already covers the timeline.".into();
            return Ok(());
        }
        let titles = titles_in_range(&self.edit.titles, &range);
        let sources = sources_in_range(&self.edit.sources, &range);
        let frames = self.edit.frames[range.clone()].to_vec();
        self.replace(0..total, frames, &sources);
        self.edit.titles = titles;
        self.edit.start = None;
        self.edit.end = None;
        self.activity = "Cropped the timeline to the selection.".into();
        Ok(())
    }

    fn analyze(&mut self) -> Result<()> {
        if self.analyze.is_some() {
            return Err("The source is already being analyzed.".into());
        }
        if self.format.kind() != codec::Kind::Mp3 {
            return Err("Analysis reports are MP3-specific in this build.".into());
        }
        if self.combined {
            return Err("This window combines several files, so there is no single source MP3 to analyze. Open the file you want in its own window and analyze it there.".into());
        }
        let path = self.path.clone();
        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("MP3 analysis".into())
            .spawn(move || {
                let result = report::analyze_file(&path);
                let _ = sender.send(result);
            })?;
        self.analyze = Some(receiver);
        self.activity = "Analyzing the source MP3 (read-only)...".into();
        Ok(())
    }

    fn jump_to(&mut self) -> Result<()> {
        let initial = jump_initial_text(
            &self.edit.titles,
            self.format,
            self.title_anchor,
            self.position(),
        );
        let Some(text) = self.modal(|| {
            prompt(
                Some(self.window),
                "Jump to time",
                "Enter a time as ss, mm:ss, or hh:mm:ss, or a CUE title as t and its number, for example t24. The field starts at the playhead.",
                &initial,
            )
        }) else {
            return Ok(());
        };
        match parse_jump(&text)? {
            JumpTarget::Title(number) => {
                let index = self.title_index(number)?;
                let frame = self.edit.titles[index].frame;
                self.seek(frame)?;
                self.title_anchor = Some(frame);
                let message = self.title_text(index);
                self.activity = message.clone();
                self.speak(&message);
            }
            JumpTarget::Time(seconds) => {
                let target = (seconds * f64::from(self.format.rate())
                    / self.format.samples() as f64)
                    .round();
                if !target.is_finite() || target > usize::MAX as f64 {
                    return Err("That time is too large.".into());
                }
                let target = target as usize;
                let end = self.edit.frames.len();
                let message = if target >= end {
                    self.seek(end)?;
                    "Jumped to the end; the requested time is past the end.".to_string()
                } else {
                    self.seek(target)?;
                    format!("Jumped to {}.", time_text(self.format, target))
                };
                self.activity = message.clone();
                self.speak(&message);
            }
        }
        Ok(())
    }

    fn title_index(&self, number: usize) -> Result<usize> {
        if self.edit.titles.is_empty() {
            return Err("This file has no CUE titles.".into());
        }
        if number == 0 {
            return Err("Title numbers start at 1.".into());
        }
        number
            .checked_sub(1)
            .filter(|&index| index < self.edit.titles.len())
            .ok_or_else(|| {
                format!(
                    "Title {number} does not exist. This file has {} title(s).",
                    self.edit.titles.len()
                )
                .into()
            })
    }

    fn title_at(&self, frame: usize) -> Option<usize> {
        title_at_frame(&self.edit.titles, frame)
    }

    fn title_text(&self, index: usize) -> String {
        let marker = &self.edit.titles[index];
        let end = self
            .edit
            .titles
            .get(index + 1)
            .map_or(self.edit.frames.len(), |next| next.frame);
        format!(
            "Title {} of {}: {}. Starts at {}. Length {}.",
            index + 1,
            self.edit.titles.len(),
            expanded_title(&marker.title, &self.edit.sources, marker.frame),
            time_text(self.format, marker.frame),
            time_text(self.format, end.saturating_sub(marker.frame))
        )
    }

    fn next_title(&mut self) -> Result<()> {
        if self.edit.titles.is_empty() {
            return Err("This file has no CUE titles.".into());
        }
        let position = self.position();
        let total = self.edit.frames.len();
        match next_title_index(&self.edit.titles, position, total) {
            Some(index) => {
                let frame = self.edit.titles[index].frame;
                self.seek(frame)?;
                self.title_anchor = Some(frame);
                let message = self.title_text(index);
                self.activity = message.clone();
                self.speak(&message);
            }
            None => {
                // Navigation never yanks the playhead to a boundary as a
                // side effect: the file end is reached with End or
                // Ctrl+End when wanted, and playing there is its own
                // decision.
                let message = "End of timeline. No next title.";
                self.activity = message.into();
                self.speak(message);
            }
        }
        Ok(())
    }

    fn previous_title(&mut self) -> Result<()> {
        if self.edit.titles.is_empty() {
            return Err("This file has no CUE titles.".into());
        }
        let position = self.position();
        let total = self.edit.frames.len();
        match previous_title_index(&self.edit.titles, position, total) {
            Some(index) => {
                let frame = self.edit.titles[index].frame;
                self.seek(frame)?;
                self.title_anchor = Some(frame);
                let message = self.title_text(index);
                self.activity = message.clone();
                self.speak(&message);
            }
            None => {
                let message = "Start of timeline. No previous title.";
                self.activity = message.into();
                self.speak(message);
            }
        }
        Ok(())
    }

    fn find_title(&self, query: &str) -> Result<usize> {
        let query = query.trim();
        if self.edit.titles.is_empty() {
            return Err("This file has no CUE titles.".into());
        }
        if query.is_empty() {
            return Err("Enter a title number or part of a title name.".into());
        }
        let numbered = if query.len() > 1 && matches!(query.as_bytes()[0], b't' | b'T') {
            &query[1..]
        } else {
            query
        };
        if let Ok(number) = numbered.trim().parse::<usize>() {
            return self.title_index(number);
        }
        let needle = query.to_lowercase();
        self.edit
            .titles
            .iter()
            .position(|marker| {
                expanded_title(&marker.title, &self.edit.sources, marker.frame)
                    .to_lowercase()
                    .contains(&needle)
            })
            .ok_or_else(|| format!("No title contains \"{query}\".").into())
    }

    fn go_to_title(&mut self) -> Result<()> {
        if self.edit.titles.is_empty() {
            return Err("This file has no CUE titles.".into());
        }
        let Some(text) = self.modal(|| {
            prompt(
                Some(self.window),
                "Go to title",
                "Enter a title number, t and a number, or part of a title name.",
                "",
            )
        }) else {
            return Ok(());
        };
        let index = self.find_title(&text)?;
        let frame = self.edit.titles[index].frame;
        self.seek(frame)?;
        self.title_anchor = Some(frame);
        let message = self.title_text(index);
        self.activity = message.clone();
        self.speak(&message);
        Ok(())
    }

    fn read_titles(&self) -> Result<()> {
        if self.edit.titles.is_empty() {
            return Err("This file has no CUE titles.".into());
        }
        let total = self.edit.frames.len();
        let mut text = format!(
            "{} CUE title(s). Times start from the timeline start.\r\n\r\n",
            self.edit.titles.len()
        );
        for (index, marker) in self.edit.titles.iter().enumerate() {
            let end = self
                .edit
                .titles
                .get(index + 1)
                .map_or(total, |next| next.frame);
            text.push_str(&format!(
                "{}. {}  Start {}  Length {}\r\n",
                index + 1,
                expanded_title(&marker.title, &self.edit.sources, marker.frame),
                time_text(self.format, marker.frame),
                time_text(self.format, end.saturating_sub(marker.frame))
            ));
        }
        let title = format!("CUE titles - {}", name(&self.path));
        show_report(
            self.window,
            &title,
            "Read-only title list. The source file was not modified.",
            "Save title list",
            &report::suggested_name(&self.path, "titles"),
            text,
        );
        Ok(())
    }

    /// Snapshot the timeline for undo before a titles-only edit. Unlike a
    /// frame edit, playback can continue through it; the playhead is synced
    /// into the snapshot first, the way a frame edit's stop does, so undo
    /// restores a meaningful position. The title navigation anchor and the
    /// announce-while-playing tracker are reset, the way the Titles > Announce
    /// toggle resets them.
    fn record_title_edit(&mut self) {
        self.edit.cursor = self.position();
        self.title_anchor = None;
        self.last_title = None;
        if self.undo.len() == 32 {
            self.undo.remove(0);
        }
        self.undo.push(self.edit.clone());
        self.redo.clear();
        self.edit.revision = self.next_revision;
        self.next_revision += 1;
    }

    /// Add a cue point at the playhead. The name prompt is prefilled with the
    /// cue point that contains the playhead, so a series can be typed as
    /// "part 1", then accepted as "part 2" and "part 3". Titles can be added
    /// to any file, whether or not it arrived with a CUE sheet; a saved
    /// timeline then writes the CUE sheet beside the export.
    fn add_title(&mut self) -> Result<()> {
        let position = self.position();
        let total = self.edit.frames.len();
        if position >= total {
            return Err(
                "The playhead is at the end of the file. Cue points must lie inside the audio."
                    .into(),
            );
        }
        if self
            .edit
            .titles
            .iter()
            .any(|marker| marker.frame == position)
        {
            return Err(format!(
                "A cue point already starts at {}.",
                time_text(self.format, position)
            )
            .into());
        }
        let previous = self
            .title_at(position)
            .map_or(String::new(), |index| self.edit.titles[index].title.clone());
        let Some(name) = self.modal(|| {
            prompt(
                Some(self.window),
                "Add cue point",
                &format!(
                    "Name for the cue point at {}. Leave it blank for {UNTITLED}. The name may carry $file, which stands for the file the audio at it came from.",
                    time_text(self.format, position)
                ),
                &previous,
            )
        }) else {
            return Ok(());
        };
        self.record_title_edit();
        let index = insert_title(&mut self.edit.titles, position, &name);
        let marker = &self.edit.titles[index];
        let message = format!(
            "Added cue point {} ({}) at {}.",
            index + 1,
            expanded_title(&marker.title, &self.edit.sources, marker.frame),
            time_text(self.format, position)
        );
        self.activity = message.clone();
        self.speak(&message);
        Ok(())
    }

    /// Rename the cue point containing the playhead: the one the navigation
    /// and delete commands address.
    fn rename_title(&mut self) -> Result<()> {
        if self.edit.titles.is_empty() {
            return Err("This file has no CUE titles.".into());
        }
        let position = self.position();
        let Some(index) = self.title_at(position) else {
            return Err(
                "The playhead is before the first cue point, so there is nothing to rename here."
                    .into(),
            );
        };
        let old = self.edit.titles[index].title.clone();
        let old_display = expanded_title(&old, &self.edit.sources, self.edit.titles[index].frame);
        let Some(name) = self.modal(|| {
            prompt(
                Some(self.window),
                "Rename cue point",
                &format!(
                    "Name for cue point {} at {}. The name may carry $file, which stands for the file the audio at it came from.",
                    index + 1,
                    time_text(self.format, self.edit.titles[index].frame)
                ),
                &old,
            )
        }) else {
            return Ok(());
        };
        let title = title_name(&name);
        if title == old {
            let message = format!("Cue point {} is already named {old_display}.", index + 1);
            self.activity = message.clone();
            self.speak(&message);
            return Ok(());
        }
        self.record_title_edit();
        self.edit.titles[index].title = title.into();
        let new_display = expanded_title(
            &self.edit.titles[index].title,
            &self.edit.sources,
            self.edit.titles[index].frame,
        );
        let message = format!(
            "Renamed cue point {} from {old_display} to {new_display}.",
            index + 1
        );
        self.activity = message.clone();
        self.speak(&message);
        Ok(())
    }

    /// Delete the cue point containing the playhead: the last one that starts
    /// at or before it, exactly the title the navigation commands address.
    fn delete_title(&mut self) -> Result<()> {
        if self.edit.titles.is_empty() {
            return Err("This file has no CUE titles.".into());
        }
        let position = self.position();
        let Some(index) = self.title_at(position) else {
            return Err(
                "The playhead is before the first cue point, so there is nothing to delete here."
                    .into(),
            );
        };
        self.record_title_edit();
        let marker = self.edit.titles.remove(index);
        let message = format!(
            "Deleted cue point {} ({} at {}). {} cue point(s) remain.",
            index + 1,
            expanded_title(&marker.title, &self.edit.sources, marker.frame),
            time_text(self.format, marker.frame),
            self.edit.titles.len()
        );
        self.activity = message.clone();
        self.speak(&message);
        Ok(())
    }

    /// Move the cue point nearest the playhead onto the playhead.
    fn move_nearest_title(&mut self) -> Result<()> {
        if self.edit.titles.is_empty() {
            return Err("This file has no CUE titles.".into());
        }
        let position = self.position();
        let total = self.edit.frames.len();
        if position >= total {
            return Err(
                "The playhead is at the end of the file. Cue points must lie inside the audio."
                    .into(),
            );
        }
        let Some(index) = nearest_title_index(&self.edit.titles, position) else {
            return Err("This file has no CUE titles.".into());
        };
        let from = self.edit.titles[index].frame;
        let title = expanded_title(&self.edit.titles[index].title, &self.edit.sources, position);
        if from == position {
            let message = format!(
                "Cue point {} is already at {}.",
                index + 1,
                time_text(self.format, position)
            );
            self.activity = message.clone();
            self.speak(&message);
            return Ok(());
        }
        self.record_title_edit();
        self.edit.titles[index].frame = position;
        // Moving one marker cannot land on another: a marker already at the
        // playhead would have been the nearest one. The moved marker may now
        // precede markers it used to follow, so restore the sorted order.
        self.edit.titles.sort_by_key(|marker| marker.frame);
        let message = format!(
            "Moved cue point ({title}) from {} to {}.",
            time_text(self.format, from),
            time_text(self.format, position)
        );
        self.activity = message.clone();
        self.speak(&message);
        Ok(())
    }

    /// Shift every cue point by one second, for aligning titles that a station
    /// reports a fixed amount of time before or after the audio changes.
    fn shift_titles(&mut self, seconds: i32) -> Result<()> {
        if self.edit.titles.is_empty() {
            return Err("This file has no CUE titles.".into());
        }
        let total = self.edit.frames.len();
        let delta = seconds as isize * frames_per_second(self.format) as isize;
        let before = self.edit.titles.len();
        let shifted = shifted_titles(&self.edit.titles, delta, total);
        if shifted.len() < before
            && self.modal(|| {
                message_box(
                    Some(self.window),
                    MessageKind::Warning,
                    Buttons::OkCancel,
                    "Merge cue points?",
                    "Shifting would merge cue points at the file boundary. Continue?",
                )
            }) != Answer::Ok
        {
            return Ok(());
        }
        self.record_title_edit();
        self.edit.titles = shifted;
        let after = self.edit.titles.len();
        let direction = if seconds > 0 { "forward" } else { "back" };
        let mut message = format!(
            "All cue points shifted {direction} one second. {} cue point(s) now.",
            after
        );
        if after < before {
            message.push_str(" Cue points that met keep the later one.");
        }
        self.activity = message.clone();
        self.speak(&message);
        Ok(())
    }

    /// Resolve the frame for a marker command. Right after a title jump the
    /// playhead has already moved past the title start, so use the navigation
    /// anchor; otherwise use the live playhead position.
    fn marker_position(&mut self) -> usize {
        let position = self.position();
        let anchor = self.title_anchor.take();
        marker_frame(&self.edit.titles, self.format, anchor, position)
    }

    fn mark_start(&mut self) {
        let frame = self.marker_position();
        let cleared = self.edit.end.is_some_and(|end| end <= frame);
        if cleared {
            self.edit.end = None;
        }
        self.edit.start = Some(frame);
        let mut message = format!("Start marker set at {}.", time_text(self.format, frame));
        match self.edit.end {
            Some(end) if end > frame => message.push_str(&format!(
                " Selection length {}.",
                time_text(self.format, end - frame)
            )),
            _ if cleared => message.push_str(" The end marker was cleared."),
            _ => message.push_str(" Set an end marker after it."),
        }
        self.activity = message;
        self.speak(&self.activity);
    }

    fn mark_end(&mut self) {
        let frame = self.marker_position();
        let cleared = self.edit.start.is_some_and(|start| start >= frame);
        if cleared {
            self.edit.start = None;
        }
        self.edit.end = Some(frame);
        let mut message = format!("End marker set at {}.", time_text(self.format, frame));
        match self.edit.start {
            Some(start) if start < frame => message.push_str(&format!(
                " Selection length {}.",
                time_text(self.format, frame - start)
            )),
            _ if cleared => {
                message.push_str(" The start marker was cleared. Set a start marker before it.")
            }
            _ => message.push_str(" Set a start marker before it."),
        }
        self.activity = message;
        self.speak(&self.activity);
    }

    /// Move one selection edge by the current scrub step, the way Reaper's
    /// bracket keys trim a time selection. The playhead follows the moved edge
    /// and scrubs there, so the trim is audible by ear. A start edge pushed to
    /// or past the end marker clears it, and the other way around, the same
    /// rule the marker keys follow, so a selection is always valid.
    fn nudge_marker(&mut self, start: bool, delta: i32) -> Result<()> {
        let Some(frame) = (if start {
            self.edit.start
        } else {
            self.edit.end
        }) else {
            let (name, key) = if start { ("start", '[') } else { ("end", ']') };
            self.activity = format!("The {name} marker is unset. Set it with {key}.");
            self.speak(&self.activity);
            return Ok(());
        };
        let total = self.edit.frames.len();
        let moved = frame
            .saturating_add_signed(delta as isize * self.scrub_step as isize)
            .min(total);
        if moved == frame {
            let message = format!(
                "The {} marker is already at the {} of the timeline.",
                if start { "start" } else { "end" },
                if delta < 0 { "beginning" } else { "end" }
            );
            self.activity = message;
            self.speak(&self.activity);
            return Ok(());
        }
        let cleared = if start {
            let cleared = self.edit.end.is_some_and(|end| end <= moved);
            if cleared {
                self.edit.end = None;
            }
            self.edit.start = Some(moved);
            cleared
        } else {
            let cleared = self.edit.start.is_some_and(|start| start >= moved);
            if cleared {
                self.edit.start = None;
            }
            self.edit.end = Some(moved);
            cleared
        };
        self.scrub(moved)?;
        let mut message = format!(
            "{} marker moved to {}.",
            if start { "Start" } else { "End" },
            time_text(self.format, moved)
        );
        if start {
            match self.edit.end {
                Some(end) if end > moved => message.push_str(&format!(
                    " Selection length {}.",
                    time_text(self.format, end - moved)
                )),
                _ if cleared => message.push_str(" The end marker was cleared."),
                _ => message.push_str(" Set an end marker after it."),
            }
        } else {
            match self.edit.start {
                Some(start) if start < moved => message.push_str(&format!(
                    " Selection length {}.",
                    time_text(self.format, moved - start)
                )),
                _ if cleared => {
                    message.push_str(" The start marker was cleared. Set a start marker before it.")
                }
                _ => message.push_str(" Set a start marker before it."),
            }
        }
        self.activity = message;
        self.speak(&self.activity);
        Ok(())
    }

    /// Speak the playhead position and current title on demand, the way
    /// OSARA's cursor report works, without a modal dialog.
    fn report_position(&mut self) {
        let mut message = format!(
            "Position {} of {}.",
            time_text(self.format, self.position()),
            time_text(self.format, self.edit.frames.len())
        );
        if !self.edit.titles.is_empty() {
            match self.title_at(self.position()) {
                Some(index) => {
                    let marker = &self.edit.titles[index];
                    message.push_str(&format!(
                        " Title {} of {}: {}.",
                        index + 1,
                        self.edit.titles.len(),
                        expanded_title(&marker.title, &self.edit.sources, marker.frame)
                    ))
                }
                None => {
                    message.push_str(&format!(" Before title 1 of {}.", self.edit.titles.len()))
                }
            }
        }
        self.activity = message;
        self.speak(&self.activity);
    }

    /// Speak the time selection on demand: its start, end, and length, or
    /// which marker is still missing.
    fn report_selection(&mut self) {
        let message = match (self.edit.start, self.edit.end) {
            (Some(start), Some(end)) if start < end => format!(
                "Selection from {} to {}, length {}.",
                time_text(self.format, start),
                time_text(self.format, end),
                time_text(self.format, end - start)
            ),
            (Some(start), _) => format!(
                "Start marker {}. Set an end marker after it.",
                time_text(self.format, start)
            ),
            (_, Some(end)) => format!(
                "End marker {}. Set a start marker before it.",
                time_text(self.format, end)
            ),
            _ => "No time selection.".into(),
        };
        self.activity = message;
        self.speak(&self.activity);
    }

    /// Home and End without a complete selection: the request is answered
    /// aloud, not silently turned into a file-boundary jump.
    fn selection_missing(&mut self, what: &str) {
        let message = format!("No time selection to jump to: {what}");
        self.activity = message.clone();
        self.speak(&message);
    }

    fn run(&mut self, command: Command) -> Result<()> {
        use Command::*;
        match command {
            Open | Close => unreachable!(),
            Save | SaveAs => self.save(matches!(command, SaveAs))?,
            SaveSelection => self.save_selection()?,
            SplitTracks => self.split_tracks()?,
            Analyze => self.analyze()?,
            InsertFile => self.insert_file()?,
            Duplicate => self.duplicate()?,
            Crop => self.crop()?,
            Beginning => self.seek(0)?,
            End => self.seek(self.edit.frames.len())?,
            Move(delta, seconds) => {
                let step = if seconds {
                    frames_per_second(self.format)
                } else {
                    self.scrub_step
                };
                // Bounded playback (a snippet or a loop) plays from the
                // cursor: nudge from the cursor itself, not the live playback
                // position, so repeated moves walk the audio one step per
                // press instead of drifting with what is sounding.
                let base = match &self.playback {
                    Some(p) if p.snippet => self.edit.cursor,
                    _ => self.position(),
                };
                let target = base.saturating_add_signed(delta as isize * step as isize);
                self.scrub(target)?;
            }
            StartMarker => self.mark_start(),
            EndMarker => self.mark_end(),
            GoStart | GoEnd => {
                let marker = if matches!(command, GoStart) {
                    self.edit.start
                } else {
                    self.edit.end
                };
                self.seek(marker.ok_or("That marker is unset.")?)?;
            }
            SelectionHome | SelectionEnd => {
                // Home and End address the selection. Without a complete one
                // they say so instead of silently turning into a file
                // boundary jump: the file boundaries are Ctrl+Home and
                // Ctrl+End, so an overshot scrub or a stray press cannot
                // masquerade as a selection jump.
                let to_start = matches!(command, SelectionHome);
                match (self.edit.start, self.edit.end) {
                    (Some(start), Some(end)) if start < end => {
                        self.seek(if to_start { start } else { end })?;
                    }
                    (Some(_), None) => {
                        self.selection_missing(
                            "the end marker is missing; press ] after the start to complete the selection",
                        );
                    }
                    (None, Some(_)) => {
                        self.selection_missing(
                            "the start marker is missing; press [ before the end to complete the selection",
                        );
                    }
                    (_, _) => {
                        self.selection_missing(
                            "mark a range with [ and ]; Ctrl+Home and Ctrl+End go to the start and end of the file",
                        );
                    }
                }
            }
            SelectionStartBack => self.nudge_marker(true, -1)?,
            SelectionStartForward => self.nudge_marker(true, 1)?,
            SelectionEndBack => self.nudge_marker(false, -1)?,
            SelectionEndForward => self.nudge_marker(false, 1)?,
            Clear => {
                // Escape is easy to press with nothing marked, so the
                // answer says what actually happened: the markers were
                // removed, or there was nothing to remove. A no-op press
                // also leaves the title-jump anchor alone, so a marker set
                // right after a title jump still snaps to that title.
                let had_selection = self.edit.start.is_some() || self.edit.end.is_some();
                if had_selection {
                    self.edit.start = None;
                    self.edit.end = None;
                    self.title_anchor = None;
                    self.freeze_status = false;
                    self.activity = "Time selection cleared.".into();
                } else {
                    self.activity = "No time selection to clear.".into();
                }
                let message = self.activity.clone();
                self.speak(&message);
            }
            SelectAll => {
                let total = self.edit.frames.len();
                self.title_anchor = None;
                self.freeze_status = false;
                if total == 0 {
                    self.activity = "The timeline is empty; there is nothing to select.".into();
                    let message = self.activity.clone();
                    self.speak(&message);
                } else {
                    self.edit.start = Some(0);
                    self.edit.end = Some(total);
                    self.report_selection();
                }
            }
            SelectToFileStart | SelectToFileEnd => {
                let position = self.position();
                let (start, end) = if matches!(command, SelectToFileStart) {
                    (0, position)
                } else {
                    (position, self.edit.frames.len())
                };
                self.edit.start = (start < end).then_some(start);
                self.edit.end = (start < end).then_some(end);
                self.title_anchor = None;
                self.freeze_status = false;
                self.report_selection();
            }
            Cut | Copy | Delete => {
                let range = self.edit.selection()?;
                let length = time_text(self.format, range.len());
                if !matches!(command, Delete) {
                    let sources = sources_in_range(&self.edit.sources, &range);
                    *self.session.clipboard.borrow_mut() = Some(Clipboard {
                        info: self.format,
                        frames: self.edit.frames[range.clone()].to_vec(),
                        sources,
                    });
                    self.activity =
                        format!("Copied selection of {length} to the DirectCut clipboard.");
                    if matches!(command, Copy) {
                        let message = self.activity.clone();
                        self.speak(&message);
                    }
                }
                if !matches!(command, Copy) {
                    self.replace(range, Vec::new(), &[]);
                    self.activity = if matches!(command, Cut) {
                        format!("Cut selection of {length}. Later audio moved earlier.")
                    } else {
                        format!("Deleted selection of {length}. Later audio moved earlier.")
                    };
                    let message = self.activity.clone();
                    self.speak(&message);
                }
            }
            Paste => {
                let clip = self
                    .session
                    .clipboard
                    .borrow()
                    .clone()
                    .ok_or("The DirectCut clipboard is empty.")?;
                check_splice_format(self.format, clip.info)?;
                let position = self.position();
                let range = self.edit.selection().unwrap_or(position..position);
                let replaced = range.start < range.end;
                let at = range.start;
                if replaced && self.replace_declined(&range, clip.frames.len()) {
                    self.activity = "The paste was cancelled.".into();
                    let message = self.activity.clone();
                    self.speak(&message);
                    return Ok(());
                }
                if self.mixing_bitrates(&clip.frames) {
                    self.activity = "The paste was cancelled.".into();
                    let message = self.activity.clone();
                    self.speak(&message);
                    return Ok(());
                }
                let count = clip.frames.len();
                let replaced_length = range.len();
                let label = clip
                    .sources
                    .first()
                    .map(|(_, label)| label.clone())
                    .unwrap_or_default();
                let same_before =
                    source_at(&self.edit.sources, at).is_some_and(|source| source == label);
                self.replace(range, clip.frames, &clip.sources);
                let lead = if replaced {
                    format!(
                        "Pasted {} frames ({}) over {} of audio at {}. The timeline is now {} long.",
                        count,
                        time_text(self.format, count),
                        time_text(self.format, replaced_length),
                        time_text(self.format, at),
                        time_text(self.format, self.edit.frames.len()),
                    )
                } else {
                    format!(
                        "Pasted {} frames ({}) at {}. The timeline is now {} long.",
                        count,
                        time_text(self.format, count),
                        time_text(self.format, at),
                        time_text(self.format, self.edit.frames.len()),
                    )
                };
                self.activity = self.after_combine(at, same_before, lead);
                let message = self.activity.clone();
                self.speak(&message);
            }
            Undo | Redo => {
                let undo = matches!(command, Undo);
                let available = if undo {
                    !self.undo.is_empty()
                } else {
                    !self.redo.is_empty()
                };
                if available {
                    // Stop first, so the snapshot moving to the other stack
                    // keeps the playhead where playback had reached.
                    self.stop_here();
                    self.title_anchor = None;
                    self.freeze_status = false;
                }
                let (from, to) = if undo {
                    (&mut self.undo, &mut self.redo)
                } else {
                    (&mut self.redo, &mut self.undo)
                };
                let message = match from.pop() {
                    Some(edit) => {
                        let left = from.len();
                        to.push(std::mem::replace(&mut self.edit, edit));
                        let mut message = format!(
                            "{} an edit. The timeline is {} long.",
                            if undo { "Undid" } else { "Redid" },
                            time_text(self.format, self.edit.frames.len())
                        );
                        if left == 0 {
                            message.push_str(if undo {
                                " Nothing more to undo."
                            } else {
                                " Nothing more to redo."
                            });
                        }
                        message
                    }
                    None => if undo {
                        "Nothing to undo."
                    } else {
                        "Nothing to redo."
                    }
                    .to_string(),
                };
                self.activity = message.clone();
                self.speak(&message);
            }
            PlayStop => {
                match self.playback.as_ref().map(|p| p.sink.is_paused()) {
                    // Space resumes a pause from the paused position, the way
                    // Reaper's space bar does.
                    Some(true) => {
                        if let Some(p) = &self.playback {
                            p.sink.play();
                        }
                    }
                    Some(false) => {
                        if let Some(p) = self.playback.take() {
                            self.edit.cursor = p.stop_return;
                        }
                    }
                    None => self.play()?,
                }
            }
            PausePlay => {
                match self.playback.as_ref().map(|p| p.sink.is_paused()) {
                    Some(true) => {
                        if let Some(p) = &self.playback {
                            p.sink.play();
                        }
                    }
                    Some(false) => {
                        // Pausing snaps the playhead to the paused position,
                        // like Reaper's pause key drops the edit cursor.
                        let position = self.position();
                        if let Some(p) = &mut self.playback {
                            p.sink.pause();
                            p.stop_return = position;
                        }
                        self.edit.cursor = position;
                    }
                    None => self.play()?,
                }
            }
            Preview => self.preview_selection()?,
            SpeedUp => self.change_speed(0.25),
            SpeedDown => self.change_speed(-0.25),
            ResetSpeed => self.set_speed(1.0),
            ZoomIn | ZoomOut => {
                let zoom_in = matches!(command, ZoomIn);
                let before = self.scrub_step;
                let zoomed = zoomed_scrub_step(before, zoom_in);
                self.scrub_step = if zoom_in {
                    zoomed
                } else {
                    zoomed.min(frames_per_second(self.format))
                };
                self.activity = if self.scrub_step == before {
                    if zoom_in {
                        "Scrub step is already 1 frame.".into()
                    } else {
                        "Scrub step is already 1 second.".into()
                    }
                } else {
                    format!("Scrub step {}.", scrub_text(self.scrub_step, self.format))
                };
                self.store_settings(|saved, editor| saved.scrub_step = editor.scrub_step);
                let message = self.activity.clone();
                self.speak(&message);
            }
            JumpTo => self.jump_to()?,
            ReportPosition => self.report_position(),
            ReportSelection => self.report_selection(),
            PreviousTitle => self.previous_title()?,
            NextTitle => self.next_title()?,
            GoToTitle => self.go_to_title()?,
            ReadTitles => self.read_titles()?,
            AddTitle => self.add_title()?,
            RenameTitle => self.rename_title()?,
            DeleteTitle => self.delete_title()?,
            MoveNearestTitle => self.move_nearest_title()?,
            ShiftTitlesBack => self.shift_titles(-1)?,
            ShiftTitlesForward => self.shift_titles(1)?,
            Status => {
                let text = self.status_text();
                self.modal(|| {
                    message_box(
                        Some(self.window),
                        MessageKind::Info,
                        Buttons::Ok,
                        "Timeline status",
                        &text,
                    );
                });
            }
            Help => {
                show_report(
                    self.window,
                    "Keyboard Shortcuts - DirectCut RS",
                    "Read or save the keyboard shortcuts.",
                    "Save keyboard shortcuts",
                    "DirectCut RS hotkeys.txt",
                    hotkeys_document(),
                );
            }
        }
        self.refresh();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Info, JumpTarget, NoCue, REPLACE_ASK_SECONDS, TitleMarker, bitrates_differ,
        boundary_ask_wanted, cue_entries, cue_titles, expanded_title, export_split_file,
        export_with_cue, frames_per_second, insert_title, is_supported_file, jump_initial_text,
        marker_frame, nearest_title_index, next_title_index, parse_jump, parse_timestamp,
        previous_title_index, replace_needs_confirm, saved_speed, scrub_snap_frames, scrub_text,
        shifted_titles, source_at, source_name, sources_in_range, speed_steps, splice_spans,
        splice_titles, split_ranges, title_at_frame, titles_in_range, unique_split_path,
        zoomed_scrub_step,
    };
    use crate::codec::{self, Frame, Frames};
    use std::{path::Path, sync::Arc};

    #[test]
    fn audio_save_names_match_the_export_format() {
        let mp3 = Info::test(44_100, 2);
        let mp2 = Info::Mp2 {
            rate: 44_100,
            channels: 2,
        };
        let aac = Info::Aac {
            profile: 1,
            rate: 44_100,
            channels: 2,
            decodable: true,
        };
        for (format, given, expected) in [
            (mp3, "episode", "episode.mp3"),
            (mp3, "episode.MP3", "episode.MP3"),
            (mp3, "v1.2/episode.part1.wav", "v1.2/episode.part1.mp3"),
            (mp2, "episode.mp3", "episode.mp2"),
            (aac, "episode.m4a", "episode.aac"),
        ] {
            assert_eq!(
                super::audio_destination(Path::new(given), format),
                Path::new(expected)
            );
        }
    }

    /// A hand-edited speed in settings.toml opens at a speed the Transport
    /// menu can show.
    #[test]
    fn saved_speeds_are_brought_onto_menu_steps() {
        assert_eq!(saved_speed(1.0), 1.0);
        assert_eq!(saved_speed(1.6), 1.5);
        assert_eq!(saved_speed(10.0), 4.0);
        assert_eq!(saved_speed(0.0), 0.25);
        assert_eq!(saved_speed(-3.0), 0.25);
        assert_eq!(saved_speed(f32::NAN), 1.0);
        assert_eq!(saved_speed(f32::INFINITY), 1.0);
        assert!(super::speed_steps().any(|step| step == saved_speed(2.37)));
    }

    fn marker(frame: usize, title: &str) -> TitleMarker {
        TitleMarker {
            frame,
            title: title.into(),
        }
    }

    fn source(frame: usize, name: &str) -> (usize, String) {
        (frame, name.to_string())
    }

    #[test]
    fn audit_real_sources_protected_but_suggestion_and_unrelated_outputs_allowed() {
        let root = tempfile::tempdir().unwrap();
        let inputs: Vec<_> = ["Album - One.mp3", "Album - Two.mp3"]
            .iter()
            .map(|n| root.path().join(n))
            .collect();
        for path in &inputs {
            std::fs::write(path, b"input").unwrap();
        }
        let sources: Vec<_> = inputs
            .iter()
            .map(|p| super::ProtectedSource::capture(p))
            .collect();
        let suggestion = super::combined_path(&inputs);
        assert_eq!(suggestion.file_name().unwrap(), "Album.mp3");
        assert!(super::check_source_destination(&suggestion, &sources).is_ok());
        for path in &inputs {
            assert!(super::check_source_destination(path, &sources).is_err());
            assert!(
                super::check_source_destination(&path.with_extension("aac"), &sources).is_err()
            );
        }
        let output = root.path().join("export.mp3");
        std::fs::write(&output, b"existing export").unwrap();
        let moved = root.path().join("moved.mp3");
        std::fs::rename(&inputs[0], &moved).unwrap();
        assert!(super::check_source_destination(&output, &sources).is_ok());
        #[cfg(windows)]
        {
            assert!(super::check_source_destination(&moved, &sources).is_err());
            let alias = root.path().join("alias.mp3");
            std::fs::hard_link(&inputs[1], &alias).unwrap();
            assert!(super::check_source_destination(&alias, &sources).is_err());
        }
        assert_eq!(std::fs::read(&moved).unwrap(), b"input");
        assert_eq!(std::fs::read(&output).unwrap(), b"existing export");
    }

    #[test]
    #[cfg(windows)]
    fn audit_cue_aliases_and_other_document_sources_are_protected() {
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("original.mp3");
        let cue = input.with_extension("cue");
        std::fs::write(&input, b"input").unwrap();
        std::fs::write(&cue, b"original markers").unwrap();
        let sources = vec![super::ProtectedSource::capture(&input)];
        let alias = root.path().join("other.cue");
        std::fs::hard_link(&cue, &alias).unwrap();
        assert!(super::check_source_destination(&alias.with_extension("mp3"), &sources).is_err());
        // The session registry stores these same immutable source guards for
        // every editor, rather than storing its synthetic display path.
        let registry_copy = sources.clone();
        assert!(super::check_source_destination(&input, &registry_copy).is_err());
        assert_eq!(std::fs::read(&cue).unwrap(), b"original markers");
    }

    #[test]
    fn audit_nested_disc_order_keeps_each_disc_together() {
        let root = tempfile::tempdir().unwrap();
        let mut expected = Vec::new();
        for disc in ["Disc 2", "Disc 10"] {
            let folder = root.path().join(disc);
            std::fs::create_dir(&folder).unwrap();
            for track in ["01.mp3", "02.mp3"] {
                let path = folder.join(track);
                std::fs::write(&path, b"test").unwrap();
                expected.push(path);
            }
        }
        assert_eq!(
            super::collect_audio_paths(vec![root.path().into()]).unwrap(),
            expected
        );
    }

    #[test]
    fn combined_names_use_shared_words_or_folder_without_creating_files() {
        let directory = tempfile::tempdir().unwrap();
        let folder = directory
            .path()
            .join("Very Special Christmas Special (Clean)");
        std::fs::create_dir(&folder).unwrap();
        let suggest = |names: &[&str]| {
            super::combined_path(
                &names
                    .iter()
                    .map(|name| folder.join(name))
                    .collect::<Vec<_>>(),
            )
        };
        assert_eq!(
            suggest(&["01 - Jeff.mp3", "02 - Filling Up.mp3"]),
            folder.join("Very Special Christmas Special (Clean).mp3")
        );
        assert_eq!(
            suggest(&[
                "01 - Christmas Show - Intro.mp3",
                "02 - Christmas Show - Finale.mp3"
            ]),
            folder.join("Christmas Show.mp3")
        );
        assert_eq!(
            suggest(&["Winter.mp3", "Winds.mp3"]),
            folder.join("Very Special Christmas Special (Clean).mp3")
        );
        assert_eq!(
            suggest(&["Track 01.mp3", "Track 02.mp3"]),
            folder.join("Very Special Christmas Special (Clean).mp3")
        );
        assert_eq!(
            suggest(&["Fête - Intro.aac", "Fête - Finale.aac"]),
            folder.join("Fête.aac")
        );
        let nested = vec![
            folder.join("Disc 1/First.mp3"),
            folder.join("Disc 2/Second.mp3"),
        ];
        assert_eq!(
            super::combined_path(&nested),
            folder.join("Disc 1/Very Special Christmas Special (Clean).mp3")
        );
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    }

    #[test]
    fn batch_import_orders_numbered_tracks_naturally() {
        let directory = tempfile::tempdir().unwrap();
        let a = directory.path().join("track 10.mp3");
        let b = directory.path().join("track 2.mp3");
        let c = directory.path().join("track 01.mp3");
        for p in [&a, &b, &c] {
            std::fs::write(p, b"audio").unwrap();
        }
        let ordered = super::collect_audio_paths(vec![directory.path().to_path_buf()]).unwrap();
        assert_eq!(ordered, vec![c, b, a]);
    }

    #[test]
    fn batch_import_ignores_non_audio_and_duplicate_paths() {
        let directory = tempfile::tempdir().unwrap();
        let audio = directory.path().join("song.MP3");
        std::fs::write(&audio, b"audio").unwrap();
        std::fs::write(directory.path().join("notes.txt"), b"notes").unwrap();
        let ordered =
            super::collect_audio_paths(vec![directory.path().to_path_buf(), audio.clone()])
                .unwrap();
        assert_eq!(ordered, vec![audio]);
    }

    #[test]
    fn batch_import_missing_nested_aliases_and_cancellation() {
        let directory = tempfile::tempdir().unwrap();
        let nested = directory.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        let audio = nested.join("épisode 2.mp3");
        std::fs::write(&audio, b"audio").unwrap();
        assert_eq!(
            super::collect_audio_paths(vec![
                directory.path().into(),
                nested.join(".").join("épisode 2.mp3")
            ])
            .unwrap(),
            vec![audio]
        );
        // A missing or unreadable file stays listed, so opening it names it.
        let missing = nested.join("missing.mp3");
        assert_eq!(
            super::collect_audio_paths(vec![missing.clone()]).unwrap(),
            vec![missing.clone()]
        );
        let error = super::build_combined(&[missing], &std::sync::atomic::AtomicBool::new(false))
            .err()
            .unwrap();
        assert!(error.to_string().contains("missing.mp3"), "{error}");
        assert!(
            super::collect_audio_paths_cancel(
                vec![nested],
                &std::sync::atomic::AtomicBool::new(true)
            )
            .is_err()
        );
        assert!(super::build_combined(&[], &std::sync::atomic::AtomicBool::new(false)).is_err());
    }

    #[test]
    #[cfg(windows)]
    fn batch_import_survives_a_locked_file_and_a_missing_folder() {
        use std::os::windows::fs::OpenOptionsExt;
        let directory = tempfile::tempdir().unwrap();
        let good = directory.path().join("01.mp3");
        let locked = directory.path().join("02.mp3");
        std::fs::write(&good, b"audio").unwrap();
        std::fs::write(&locked, b"other").unwrap();
        let _lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked)
            .unwrap();
        let found = super::collect_audio_paths_cancel(
            vec![directory.path().into(), directory.path().join("gone")],
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(found.paths, vec![good, locked]);
        assert_eq!(found.problems.len(), 1);
        assert!(found.problems[0].contains("gone"));
    }

    #[test]
    #[cfg(windows)]
    fn batch_import_skips_junctions_inside_folders() {
        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().join("real");
        let scanned = directory.path().join("scanned");
        std::fs::create_dir(&real).unwrap();
        std::fs::create_dir(&scanned).unwrap();
        std::fs::write(real.join("outside.mp3"), b"outside").unwrap();
        std::fs::write(scanned.join("inside.mp3"), b"inside").unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(scanned.join("junction"))
            .arg(&real)
            .output()
            .unwrap();
        assert!(made.status.success());
        let scan = |path: &Path| {
            super::collect_audio_paths_cancel(
                vec![path.into()],
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap()
        };
        let found = scan(&scanned);
        assert_eq!(found.paths, vec![scanned.join("inside.mp3")]);
        assert_eq!(found.problems.len(), 1, "{:?}", found.problems);
        assert!(found.problems[0].contains("junction"));
        // Chosen directly, the same link is followed.
        assert_eq!(scan(&scanned.join("junction")).paths.len(), 1);
    }

    #[cfg(windows)]
    fn make_shortcut(shortcut: &Path, target: &Path) {
        let made = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command"])
            .arg("$s = (New-Object -ComObject WScript.Shell).CreateShortcut($env:LNK); $s.TargetPath = $env:LNK_TARGET; $s.Save()")
            .env("LNK", shortcut)
            .env("LNK_TARGET", target)
            .output()
            .unwrap();
        assert!(made.status.success() && shortcut.exists(), "{made:?}");
    }

    #[test]
    #[cfg(windows)]
    fn batch_import_follows_shortcuts_to_audio_and_reports_the_rest() {
        let directory = tempfile::tempdir().unwrap();
        let elsewhere = directory.path().join("elsewhere");
        let scanned = directory.path().join("scanned");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::create_dir(&scanned).unwrap();
        let real = scanned.join("01.mp3");
        let target = elsewhere.join("zz last by its own name.mp3");
        let last = scanned.join("03.mp3");
        for (path, bytes) in [(&real, "one"), (&target, "two"), (&last, "three")] {
            std::fs::write(path, bytes).unwrap();
        }
        std::fs::write(elsewhere.join("notes.txt"), "notes").unwrap();
        make_shortcut(&scanned.join("02 - Shortcut.lnk"), &target);
        make_shortcut(&scanned.join("again.lnk"), &real);
        make_shortcut(&scanned.join("folder.lnk"), &elsewhere);
        make_shortcut(&scanned.join("broken.lnk"), &elsewhere.join("gone.mp3"));
        make_shortcut(&scanned.join("text.lnk"), &elsewhere.join("notes.txt"));
        let scan = |path: std::path::PathBuf| {
            super::collect_audio_paths_cancel(
                vec![path],
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap()
        };
        let found = scan(scanned.clone());
        // Ordered by the shortcut's name, and no file is listed twice.
        assert_eq!(found.paths, vec![real, target.clone(), last]);
        assert_eq!(found.listed[1], scanned.join("02 - Shortcut.mp3"));
        assert_eq!(found.problems.len(), 2, "{:?}", found.problems);
        for name in ["folder.lnk", "broken.lnk"] {
            assert!(found.problems.iter().any(|problem| problem.contains(name)));
        }
        // A shortcut copied on its own is followed, to a file or a folder.
        assert_eq!(
            scan(scanned.join("02 - Shortcut.lnk")).paths,
            vec![target.clone()]
        );
        assert_eq!(scan(scanned.join("folder.lnk")).paths, vec![target]);
    }

    #[test]
    fn combining_reports_mixed_mp3_bitrates() {
        // MPEG-1 Layer III, 44.1 kHz stereo; silent frames with no reservoir.
        let stream = |header: u8, length: usize| {
            let mut frame = vec![0; length];
            frame[..4].copy_from_slice(&[0xff, 0xfb, header, 0]);
            frame.repeat(12)
        };
        let directory = tempfile::tempdir().unwrap();
        let low = directory.path().join("01.mp3");
        let same = directory.path().join("02.mp3");
        let high = directory.path().join("03.mp3");
        std::fs::write(&low, stream(0x90, 417)).unwrap();
        std::fs::write(&same, stream(0x90, 417)).unwrap();
        std::fs::write(&high, stream(0xe0, 1044)).unwrap();
        let no = std::sync::atomic::AtomicBool::new(false);
        let build = |paths: &[std::path::PathBuf]| super::build_combined(paths, &no).unwrap();
        assert!(build(&[low.clone(), same.clone()]).mixed_bitrates.is_none());
        let (least, most) = build(&[low, same, high]).mixed_bitrates.unwrap();
        assert!((least - 128.0).abs() < 1.0, "{least}");
        assert!((most - 320.0).abs() < 1.0, "{most}");
    }

    #[test]
    #[cfg(windows)]
    fn batch_import_deduplicates_hard_links() {
        let directory = tempfile::tempdir().unwrap();
        let audio = directory.path().join("01.mp3");
        std::fs::write(&audio, b"audio").unwrap();
        std::fs::hard_link(&audio, directory.path().join("02.mp3")).unwrap();
        assert_eq!(
            super::collect_audio_paths(vec![directory.path().into()]).unwrap(),
            vec![audio]
        );
    }

    #[test]
    fn batch_import_rejects_corrupt_and_incompatible_audio_atomically() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("01.mp2");
        let second = directory.path().join("02.mp2");
        let mut frame = vec![0; 522]; // MPEG-1 Layer II, 160 kbps, 44.1 kHz stereo.
        frame[..4].copy_from_slice(&[0xff, 0xfd, 0x90, 0]);
        let bytes = frame.repeat(3);
        std::fs::write(&first, &bytes).unwrap();
        std::fs::write(&second, &bytes).unwrap();
        let paths = vec![first.clone(), second.clone()];
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let joined = super::build_combined(&paths, &cancelled).unwrap();
        assert_eq!(joined.timeline.frames.len(), 6);
        assert_eq!(joined.sources[1].0, 3);
        std::fs::write(&second, b"broken audio").unwrap();
        assert!(super::build_combined(&paths, &cancelled).is_err());
        frame[3] = 0xc0; // Mono must not splice into stereo.
        std::fs::write(&second, frame.repeat(3)).unwrap();
        assert!(super::build_combined(&paths, &cancelled).is_err());
        assert_eq!(std::fs::read(&first).unwrap(), bytes);
        let aac = Info::Aac {
            profile: 1,
            rate: 44_100,
            channels: 2,
            decodable: true,
        };
        assert!(super::check_splice_format(Info::test(44_100, 2), aac).is_err());
        assert!(
            super::check_splice_format(
                aac,
                Info::Aac {
                    profile: 2,
                    rate: 44_100,
                    channels: 2,
                    decodable: true
                }
            )
            .is_err()
        );
    }

    /// Opt-in real media audit; writes only beneath target/batch-import-audit.
    #[test]
    #[ignore = "requires DIRECTCUT_BATCH_FIXTURE pointing to a media folder"]
    fn batch_import_real_media_roundtrip() {
        use sha2::{Digest, Sha256};
        let directory = std::env::var_os("DIRECTCUT_BATCH_FIXTURE").expect("fixture folder");
        let paths = super::collect_audio_paths(vec![directory.into()]).unwrap();
        assert!(paths.len() > 1);
        let hashes: Vec<_> = paths
            .iter()
            .map(|p| Sha256::digest(std::fs::read(p).unwrap()))
            .collect();
        let opened =
            super::build_combined(&paths, &std::sync::atomic::AtomicBool::new(false)).unwrap();
        assert!(opened.combined);
        let info = opened.timeline.info;
        let total = opened.timeline.frames.len();
        let titles = cue_titles(opened.cue_entries, info, total);
        assert_eq!(titles.len(), paths.len());
        for (title, (offset, _)) in titles.iter().zip(&opened.sources) {
            assert_eq!(title.frame, *offset);
        }
        let entries = cue_entries(&titles, &opened.sources, info, total);
        let folder = Path::new("target/batch-import-audit");
        std::fs::create_dir_all(folder).unwrap();
        let run = tempfile::Builder::new()
            .prefix("run-")
            .tempdir_in(folder)
            .unwrap();
        let output = run.path().join(format!("Combined.{}", info.extension()));
        let cue = output.with_extension("cue");
        let outcome = export_with_cue(
            &output,
            info,
            opened.timeline.frames,
            Some((cue.clone(), entries)),
            None,
            None,
            None,
            &crate::audio::SaveProgress::default(),
        )
        .unwrap();
        assert!(outcome.cue_error.is_none(), "{:?}", outcome.cue_error);
        let reopened = codec::open(&std::fs::read(&output).unwrap()).unwrap();
        assert!(!reopened.has_gaps());
        assert_eq!(reopened.frames.len(), total);
        let cue_text = std::fs::read_to_string(&cue).unwrap();
        assert!(cue_text.contains(&format!(
            "FILE \"{}\"",
            output.file_name().unwrap().to_string_lossy()
        )));
        assert!(!cue_text.contains(super::FILE_TOKEN));
        let sheet = crate::stream::read_cue(&cue).unwrap();
        let reopened_titles = cue_titles(sheet, info, total);
        assert_eq!(reopened_titles.len(), titles.len());
        for (actual, expected) in reopened_titles.iter().zip(&titles) {
            assert_eq!(actual.frame, expected.frame);
            assert_eq!(
                actual.title,
                expanded_title(&expected.title, &opened.sources, expected.frame)
            );
        }
        for (path, hash) in paths.iter().zip(hashes) {
            assert_eq!(Sha256::digest(std::fs::read(path).unwrap()), hash);
        }
        println!(
            "Combined {} files into {} frames; CUE markers round-trip and source hashes are unchanged. Output: {}",
            paths.len(),
            total,
            output.display()
        );
    }

    #[test]
    fn combining_audio_rejects_different_sample_rates() {
        let destination = Info::test(44_100, 2);
        let incoming = Info::test(48_000, 2);
        let error = super::check_splice_format(destination, incoming)
            .unwrap_err()
            .to_string();
        assert!(error.contains("48000 Hz"));
        assert!(error.contains("44100 Hz"));
        assert!(super::check_splice_format(destination, destination).is_ok());
    }

    /// The split naming rule: a free suggestion is used as is; a taken one
    /// becomes the first free numbered sibling.
    #[test]
    fn unique_split_path_skips_taken_names() {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().join("01 song.mp3");
        assert_eq!(unique_split_path(base.clone()), base);
        std::fs::write(&base, b"x").unwrap();
        assert_eq!(
            unique_split_path(base.clone()),
            directory.path().join("01 song 2.mp3")
        );
        std::fs::write(directory.path().join("01 song 2.mp3"), b"x").unwrap();
        assert_eq!(
            unique_split_path(base.clone()),
            directory.path().join("01 song 3.mp3")
        );
    }

    /// A real export failure is reported as an error rather than a rename,
    /// and nothing is written to the suggested name.
    #[test]
    fn export_split_file_reports_real_failures() {
        let directory = tempfile::tempdir().unwrap();
        let suggested = directory.path().join("01 x.mp3");
        let frames = vec![Arc::new(Frame::Data(vec![0u8; 10].into_boxed_slice()))];
        let error =
            export_split_file(suggested.clone(), Info::test(44_100, 2), frames).unwrap_err();
        assert!(!error.is_empty());
        assert!(!suggested.exists());
    }

    /// A CUE write failure still saves the audio and is reported as a
    /// warning inside a successful outcome; the editor decides cleanliness.
    #[test]
    fn export_with_cue_reports_cue_failures_without_blocking_audio() {
        let directory = tempfile::tempdir().unwrap();
        let audio = directory.path().join("show.aac");
        let frames = vec![Arc::new(Frame::Data(vec![1, 2].into_boxed_slice()))];
        let info = Info::Aac {
            profile: 1,
            rate: 44_100,
            channels: 2,
            decodable: false,
        };
        let cue = Some((
            directory.path().join("missing").join("show.cue"),
            vec![(0.0, "A".to_string())],
        ));
        let outcome = export_with_cue(
            &audio,
            info,
            frames.clone(),
            cue,
            None,
            None,
            None,
            &crate::audio::SaveProgress::default(),
        )
        .unwrap();
        assert!(outcome.cue.is_none());
        assert!(outcome.cue_error.as_deref().unwrap().contains("show.cue"));
        assert_eq!(std::fs::read(&audio).unwrap(), vec![1, 2]);
    }

    /// When no titles remain, a CUE sheet this window wrote earlier is
    /// removed with the save; a foreign sheet is left in place and reported.
    #[test]
    fn export_with_cue_removes_an_obsolete_cue_sheet() {
        let directory = tempfile::tempdir().unwrap();
        let audio = directory.path().join("show.aac");
        let stale = directory.path().join("show.cue");
        std::fs::write(&stale, b"old markers").unwrap();
        let frames = vec![Arc::new(Frame::Data(vec![3].into_boxed_slice()))];
        let info = Info::Aac {
            profile: 1,
            rate: 44_100,
            channels: 2,
            decodable: false,
        };
        let outcome = export_with_cue(
            &audio,
            info,
            frames.clone(),
            None,
            Some(NoCue::Note(
                "No CUE sheet was written: no title markers remain.".into(),
            )),
            Some((stale.clone(), b"old markers".to_vec())),
            None,
            &crate::audio::SaveProgress::default(),
        )
        .unwrap();
        assert_eq!(outcome.removed_cue.as_deref(), Some(stale.as_path()));
        assert!(!stale.exists());
        assert!(outcome.cue_error.is_none());
        std::fs::write(&stale, b"foreign").unwrap();
        let outcome = export_with_cue(
            &audio,
            info,
            frames,
            None,
            Some(NoCue::LeftInPlace(
                "The existing CUE sheet was left in place, so reopening this file will show its markers.".into(),
            )),
            None,
            None,
            &crate::audio::SaveProgress::default(),
        )
        .unwrap();
        assert!(outcome.removed_cue.is_none());
        assert_eq!(std::fs::read(&stale).unwrap(), b"foreign");
        assert!(
            outcome
                .cue_error
                .as_deref()
                .unwrap()
                .contains("left in place")
        );
    }

    #[test]
    fn split_ranges_cut_at_titles_and_skip_leading_audio() {
        let titles = vec![marker(0, "A"), marker(31, "B"), marker(59, "C")];
        assert_eq!(split_ranges(&titles, 148), vec![0..31, 31..59, 59..148]);

        // A CUE whose first entry is not at the start: leading audio belongs
        // to no track and is left out, the way Trim Archive leaves it out.
        let titles = vec![marker(10, "A"), marker(50, "B")];
        assert_eq!(split_ranges(&titles, 80), vec![10..50, 50..80]);

        // One title covers everything after it.
        let titles = vec![marker(0, "A")];
        assert_eq!(split_ranges(&titles, 100), vec![0..100]);
        let titles = vec![marker(30, "A")];
        assert_eq!(split_ranges(&titles, 100), vec![30..100]);

        // A title at the very end holds no audio and gets no file.
        let titles = vec![marker(50, "A"), marker(100, "B")];
        assert_eq!(split_ranges(&titles, 100), vec![50..100]);
    }

    #[test]
    fn supported_files_match_the_open_filter() {
        assert!(is_supported_file(Path::new("a.mp3")));
        assert!(is_supported_file(Path::new("A.MP3")));
        assert!(is_supported_file(Path::new("b.mp2")));
        assert!(is_supported_file(Path::new("c.aac")));
        assert!(!is_supported_file(Path::new("d.mp4")));
        assert!(!is_supported_file(Path::new("e.txt")));
        assert!(!is_supported_file(Path::new("mp3")));
    }

    #[test]
    fn parses_seconds_minutes_and_hours() {
        assert_eq!(parse_timestamp("5").unwrap(), 5.0);
        assert_eq!(parse_timestamp("5.5").unwrap(), 5.5);
        assert_eq!(parse_timestamp("2:03").unwrap(), 123.0);
        assert_eq!(parse_timestamp("1:02:03").unwrap(), 3723.0);
        assert_eq!(parse_timestamp("90").unwrap(), 90.0);
        assert_eq!(parse_timestamp("90:00").unwrap(), 5400.0);
        assert_eq!(parse_timestamp(" 1 : 02 : 03.5 ").unwrap(), 3723.5);
    }

    #[test]
    fn rejects_malformed_times() {
        for text in ["", ":", "1:", ":2", "1:2:3:4", "one", "-1", "1:-2"] {
            assert!(
                parse_timestamp(text).is_err(),
                "{text:?} should be rejected"
            );
        }
        assert!(parse_timestamp("1:60").is_err());
        assert!(parse_timestamp("1:60:00").is_err());
        assert!(parse_timestamp("1:00:60").is_err());
    }

    #[test]
    fn parses_title_jumps() {
        assert_eq!(parse_jump("t24").unwrap(), JumpTarget::Title(24));
        assert_eq!(parse_jump(" T1 ").unwrap(), JumpTarget::Title(1));
        assert_eq!(parse_jump("24").unwrap(), JumpTarget::Time(24.0));
        assert_eq!(parse_jump("1:02:03").unwrap(), JumpTarget::Time(3723.0));
        for text in ["t0", "t", "t2:03", "t-1"] {
            assert!(parse_jump(text).is_err(), "{text:?} should be rejected");
        }
    }

    #[test]
    fn cue_titles_snap_to_frames_and_keep_the_later_duplicate() {
        let format = Info::test(44_100, 2);
        let frame = format.samples() as f64 / f64::from(format.rate());
        let entries = vec![
            (0.0, "A".into()),
            (frame * 5.0 + 0.000_001, "B".into()),
            (frame * 5.0, "C".into()),
            (frame * 10.0, "Past end".into()),
        ];
        assert_eq!(
            cue_titles(entries, format, 10),
            vec![marker(0, "A"), marker(5, "C")]
        );
    }

    #[test]
    fn splice_titles_shifts_later_titles_and_drops_enclosed_ones() {
        let mut titles = vec![
            marker(0, "A"),
            marker(5, "B"),
            marker(10, "C"),
            marker(15, "D"),
        ];
        splice_titles(&mut titles, 5, 15, 0, 10);
        assert_eq!(titles, vec![marker(0, "A"), marker(5, "D")]);

        let mut titles = vec![marker(0, "A"), marker(10, "B")];
        splice_titles(&mut titles, 5, 5, 3, 23);
        assert_eq!(titles, vec![marker(0, "A"), marker(13, "B")]);

        let mut titles = vec![marker(0, "A"), marker(10, "B")];
        splice_titles(&mut titles, 10, 10, 3, 23);
        assert_eq!(titles, vec![marker(0, "A"), marker(10, "B")]);

        let mut titles = vec![marker(0, "A"), marker(10, "B"), marker(20, "C")];
        splice_titles(&mut titles, 8, 12, 0, 30);
        assert_eq!(titles, vec![marker(0, "A"), marker(16, "C")]);
    }

    #[test]
    fn deleting_audio_ripples_later_cue_points_by_the_deleted_length() {
        // A stutter is cut out between cue points, the way a careful edit
        // removes a stumble from speech: the cue points before the cut keep
        // their frames, and every cue point after it moves back by exactly
        // the deleted length — in frames, and therefore in time.
        let mut titles = vec![
            marker(0, "A"),
            marker(100, "B"),
            marker(250, "C"),
            marker(400, "D"),
        ];
        // What Delete Selection runs on a 450-frame timeline:
        // replace(100..150, []), leaving 400 frames.
        splice_titles(&mut titles, 100, 150, 0, 400);
        assert_eq!(
            titles,
            vec![
                marker(0, "A"),
                marker(100, "B"),
                marker(200, "C"),
                marker(350, "D"),
            ]
        );
    }

    #[test]
    fn a_cue_point_at_the_deleted_ranges_end_lands_on_the_splice() {
        // Deleting a whole track: its own cue point vanishes, the following
        // track's cue point lands exactly on the splice, and the track before
        // the deleted one keeps its position.
        let mut titles = vec![
            marker(0, "A"),
            marker(10, "B"),
            marker(20, "C"),
            marker(30, "D"),
        ];
        splice_titles(&mut titles, 10, 20, 0, 40);
        assert_eq!(
            titles,
            vec![marker(0, "A"), marker(10, "C"), marker(20, "D")]
        );
    }

    #[test]
    fn rippled_cue_points_write_exact_cue_times() {
        // Ripple moves markers by whole frames and CUE seconds derive from
        // frames, so a delete shifts every later track start by exactly the
        // deleted duration, never a rounded approximation.
        let format = Info::test(44_100, 2);
        let mut titles = vec![marker(0, "A"), marker(400, "B")];
        // Delete frames 100..200, exactly one second of audio.
        splice_titles(&mut titles, 100, 200, 0, 900);
        assert_eq!(titles, vec![marker(0, "A"), marker(300, "B")]);
        let entries = cue_entries(&titles, &[], format, 900);
        // The same multiply-then-divide the CUE writer uses.
        let second = 300.0 * format.samples() as f64 / f64::from(format.rate());
        assert_eq!(
            entries,
            vec![(0.0, "A".to_string()), (second, "B".to_string())]
        );
    }

    #[test]
    fn cue_points_insert_in_sorted_position() {
        let mut titles = vec![marker(100, "A"), marker(500, "B")];
        assert_eq!(insert_title(&mut titles, 300, " part 2 "), 1);
        assert_eq!(
            titles,
            vec![marker(100, "A"), marker(300, "part 2"), marker(500, "B")]
        );
        assert_eq!(insert_title(&mut titles, 0, ""), 0);
        assert_eq!(insert_title(&mut titles, 1000, "part 3"), 4);
        assert_eq!(
            titles,
            vec![
                marker(0, "Untitled"),
                marker(100, "A"),
                marker(300, "part 2"),
                marker(500, "B"),
                marker(1000, "part 3"),
            ]
        );
    }

    #[test]
    fn nearest_cue_point_prefers_the_earlier_tie() {
        let titles = vec![marker(100, "A"), marker(500, "B"), marker(900, "C")];
        assert_eq!(nearest_title_index(&titles, 100), Some(0));
        assert_eq!(nearest_title_index(&titles, 200), Some(0));
        assert_eq!(nearest_title_index(&titles, 300), Some(0));
        assert_eq!(nearest_title_index(&titles, 301), Some(1));
        assert_eq!(nearest_title_index(&titles, 800), Some(2));
        assert_eq!(nearest_title_index(&titles, 1000), Some(2));
        assert_eq!(nearest_title_index(&[], 5), None);
    }

    #[test]
    fn shifting_cue_points_clamps_into_the_timeline_and_keeps_the_later_one() {
        let titles = vec![marker(100, "A"), marker(200, "B")];
        assert_eq!(
            shifted_titles(&titles, 38, 1000),
            vec![marker(138, "A"), marker(238, "B")]
        );
        // Negative shifts clamp at the start; both markers meet at frame 0 and
        // the later one survives.
        let titles = vec![marker(0, "A"), marker(5, "B")];
        assert_eq!(shifted_titles(&titles, -10, 1000), vec![marker(0, "B")]);
        // Positive shifts clamp at the last frame of the timeline.
        let titles = vec![marker(0, "A"), marker(5, "B")];
        assert_eq!(shifted_titles(&titles, 10, 8), vec![marker(7, "B")]);
    }

    #[test]
    fn crop_titles_keep_intersecting_titles_and_synthesize_the_holder() {
        let titles = vec![marker(0, "A"), marker(10, "B"), marker(20, "C")];
        assert_eq!(
            titles_in_range(&titles, &(5..25)),
            vec![marker(0, "A"), marker(5, "B"), marker(15, "C")]
        );
        assert_eq!(
            titles_in_range(&titles, &(10..25)),
            vec![marker(0, "B"), marker(10, "C")]
        );
        assert_eq!(titles_in_range(&titles, &(10..12)), vec![marker(0, "B")]);
    }

    #[test]
    fn title_navigation_is_relative_to_the_containing_title() {
        let titles = vec![marker(0, "A"), marker(10, "B"), marker(20, "C")];
        // Next skips the containing title, including from its exact start.
        assert_eq!(next_title_index(&titles, 0, 30), Some(1));
        assert_eq!(next_title_index(&titles, 5, 30), Some(1));
        assert_eq!(next_title_index(&titles, 10, 30), Some(2));
        assert_eq!(next_title_index(&titles, 25, 30), None);
        assert_eq!(next_title_index(&titles, 30, 30), None);
        // Previous goes to the title before the containing one, even when
        // playback has already moved the playhead past a title start.
        assert_eq!(previous_title_index(&titles, 0, 30), None);
        assert_eq!(previous_title_index(&titles, 5, 30), None);
        assert_eq!(previous_title_index(&titles, 10, 30), Some(0));
        assert_eq!(previous_title_index(&titles, 15, 30), Some(0));
        assert_eq!(previous_title_index(&titles, 25, 30), Some(1));
        // At the end of the timeline, previous reaches the last title.
        assert_eq!(previous_title_index(&titles, 30, 30), Some(2));
        // Titles do not have to start at frame 0.
        let late = vec![marker(5, "A"), marker(15, "B")];
        assert_eq!(next_title_index(&late, 0, 30), Some(0));
        assert_eq!(previous_title_index(&late, 0, 30), None);
        assert_eq!(previous_title_index(&late, 5, 30), None);
        // Inside the last title: previous is the title before it.
        assert_eq!(previous_title_index(&late, 29, 30), Some(0));
        // At the end of the timeline: previous is the last title.
        assert_eq!(previous_title_index(&late, 30, 30), Some(1));
        assert_eq!(title_at_frame(&late, 4), None);
        assert_eq!(title_at_frame(&late, 5), Some(0));
        assert_eq!(title_at_frame(&late, 30), Some(1));
    }

    #[test]
    fn markers_snap_to_a_recent_title_jump() {
        let format = Info::test(44_100, 2);
        let titles = vec![marker(0, "A"), marker(100, "B"), marker(2000, "C")];
        let second = (f64::from(format.rate()) / format.samples() as f64).round() as usize;
        // Still inside the jumped-to title and within the snap window.
        assert_eq!(
            marker_frame(&titles, format, Some(100), 100 + second / 4),
            100
        );
        // Same title, but too long after the jump: no snap.
        assert_eq!(
            marker_frame(&titles, format, Some(100), 100 + 3 * second),
            100 + 3 * second
        );
        // Playback has moved into a later title: no snap.
        assert_eq!(marker_frame(&titles, format, Some(100), 2100), 2100);
        // No anchor: use the playhead.
        assert_eq!(marker_frame(&titles, format, None, 105), 105);
    }

    #[test]
    fn scrub_zoom_halves_and_doubles_within_limits() {
        let format = Info::test(44_100, 2);
        let max = frames_per_second(format);
        assert_eq!(max, 39);
        // Zooming in halves and stops at one frame.
        assert_eq!(zoomed_scrub_step(16, true), 8);
        assert_eq!(zoomed_scrub_step(2, true), 1);
        assert_eq!(zoomed_scrub_step(1, true), 1);
        // Zooming out doubles and stops at one second of frames.
        assert_eq!(zoomed_scrub_step(1, false), 2);
        assert_eq!(zoomed_scrub_step(32, false).min(max), max);
        assert_eq!(zoomed_scrub_step(max, false).min(max), max);
    }

    #[test]
    fn scrub_text_reports_frames_and_milliseconds() {
        let format = Info::test(44_100, 2);
        assert_eq!(scrub_text(1, format), "1 frame (26 ms)");
        assert_eq!(scrub_text(2, format), "2 frames (52 ms)");
        assert_eq!(
            scrub_text(frames_per_second(format), format),
            "39 frames (1019 ms)"
        );
    }

    #[test]
    fn scrub_snippet_is_about_a_tenth_of_a_second() {
        let format = Info::test(44_100, 2);
        assert_eq!(scrub_snap_frames(format), 4);
        // Slow formats still get at least one frame.
        assert_eq!(scrub_snap_frames(Info::test(8_000, 1)), 1);
    }

    #[test]
    fn speed_steps_cover_the_varispeed_range() {
        let steps: Vec<f32> = speed_steps().collect();
        assert_eq!(steps.len(), 16);
        assert_eq!(steps[0], 0.25);
        assert_eq!(steps[8], 2.25);
        assert_eq!(steps[15], 4.0);
    }

    #[test]
    fn cue_entries_use_derived_start_times() {
        let format = Info::test(44_100, 2);
        let frame = format.samples() as f64 / f64::from(format.rate());
        let titles = vec![marker(0, "A"), marker(10, "B")];
        let entries = cue_entries(&titles, &[], format, 20);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0], (0.0, "A".into()));
        assert!((entries[1].0 - frame * 10.0).abs() < 1e-9);
        assert_eq!(entries[1].1, "B");
    }

    // ---------- file sources and the $file name token ----------

    #[test]
    fn source_at_prefers_the_span_starting_at_the_frame() {
        let sources = vec![source(0, "a"), source(50, "b")];
        assert_eq!(source_at(&sources, 0), Some("a"));
        assert_eq!(source_at(&sources, 49), Some("a"));
        // A cue point exactly at the boundary names the pasted file.
        assert_eq!(source_at(&sources, 50), Some("b"));
        assert_eq!(source_at(&sources, 500), Some("b"));
        assert_eq!(source_at(&[], 0), None);
    }

    #[test]
    fn spans_follow_inserts_deletes_and_replacements() {
        // Insert at the end: the pasted file's span starts where it lands.
        let mut sources = vec![source(0, "a")];
        splice_spans(&mut sources, 100, 100, 100, &[source(0, "b")], 50);
        assert_eq!(sources, vec![source(0, "a"), source(100, "b")]);

        // Insert at the start: the opened file's span moves past the block.
        let mut sources = vec![source(0, "a")];
        splice_spans(&mut sources, 100, 0, 0, &[source(0, "b")], 50);
        assert_eq!(sources, vec![source(0, "b"), source(50, "a")]);

        // Inserting audio of the same file merges into one span.
        let mut sources = vec![source(0, "a")];
        splice_spans(&mut sources, 100, 100, 100, &[source(0, "a")], 50);
        assert_eq!(sources, vec![source(0, "a")]);

        // A delete that crosses a boundary keeps both sides exact: frames
        // 40..50 were "a" and survive the delete of 40..60.
        let mut sources = vec![source(0, "a"), source(50, "b"), source(120, "a")];
        splice_spans(&mut sources, 150, 40, 60, &[], 0);
        assert_eq!(
            sources,
            vec![source(0, "a"), source(40, "b"), source(100, "a")]
        );

        // A paste that replaces audio with another file's frames.
        let mut sources = vec![source(0, "a")];
        splice_spans(&mut sources, 100, 20, 80, &[source(0, "c")], 10);
        assert_eq!(
            sources,
            vec![source(0, "a"), source(20, "c"), source(30, "a")]
        );

        // Replacing with the same file's audio merges back into one span.
        let mut sources = vec![source(0, "a")];
        splice_spans(&mut sources, 100, 20, 80, &[source(0, "a")], 10);
        assert_eq!(sources, vec![source(0, "a")]);

        // Deleting everything empties the spans.
        let mut sources = vec![source(0, "a"), source(50, "b")];
        splice_spans(&mut sources, 100, 0, 100, &[], 0);
        assert!(sources.is_empty());
    }

    #[test]
    fn sources_in_range_rebases_like_titles() {
        let sources = vec![source(0, "a"), source(10, "b"), source(20, "c")];
        assert_eq!(
            sources_in_range(&sources, &(5..25)),
            vec![source(0, "a"), source(5, "b"), source(15, "c")]
        );
        assert_eq!(sources_in_range(&sources, &(10..12)), vec![source(0, "b")]);
        assert!(sources_in_range(&sources, &(20..20)).is_empty());
    }

    #[test]
    fn file_token_expands_to_the_audio_s_file() {
        let sources = vec![source(0, "show"), source(50, "promo")];
        assert_eq!(
            expanded_title("Intro - $file", &sources, 10),
            "Intro - show"
        );
        // A cue point exactly at the boundary names the pasted file.
        assert_eq!(expanded_title("$file", &sources, 50), "promo");
        // Names without the token are untouched.
        assert_eq!(expanded_title("plain", &sources, 10), "plain");
        // A timeline without source information expands to an empty string.
        assert_eq!(expanded_title("$file", &[], 0), "");
    }

    #[test]
    fn selection_cue_uses_rebased_source() {
        let sources = vec![source(0, "first.mp3"), source(50, "second.mp3")];
        let titles = vec![marker(50, "$file")];
        let range = 50..100;
        let entries = cue_entries(
            &titles_in_range(&titles, &range),
            &sources_in_range(&sources, &range),
            Info::test(44_100, 2),
            range.len(),
        );
        assert_eq!(entries, vec![(0.0, "second".into())]);
    }

    #[test]
    fn same_named_sources_keep_distinct_spans() {
        let first = "Monday/Part 1.mp3";
        let second = "Tuesday/Part 1.mp3";
        let mut sources = vec![source(0, first)];
        splice_spans(&mut sources, 50, 50, 50, &[source(0, second)], 50);
        assert_eq!(sources.len(), 2);
        assert_eq!(source_at(&sources, 50), Some(second));
        assert_eq!(expanded_title("$file", &sources, 50), "Part 1");
    }

    #[test]
    fn source_names_drop_the_extension() {
        assert_eq!(source_name(Path::new("C:\\x\\take 1.mp3")), "take 1");
        assert_eq!(source_name(Path::new("take 1.mp3")), "take 1");
        assert_eq!(source_name(Path::new("noext")), "noext");
    }

    // ---------- the combine warnings ----------

    #[test]
    fn bitrate_differences_are_judged_at_whole_kbps() {
        assert!(!bitrates_differ(Some(128.0), Some(128.03)));
        assert!(bitrates_differ(Some(128.0), Some(128.5)));
        assert!(bitrates_differ(Some(128.0), Some(192.0)));
        assert!(!bitrates_differ(None, Some(128.0)));
        assert!(!bitrates_differ(None, None));
    }

    #[test]
    fn average_kbps_is_frame_bytes_over_duration() {
        let info = Info::test(44_100, 2);
        let frames: Frames = (0..100)
            .map(|_| Arc::new(Frame::Data(vec![0u8; 441].into_boxed_slice())))
            .collect();
        let kbps = codec::average_kbps(info, &frames).unwrap();
        // 100 frames of 441 bytes over 100 * 1152 samples at 44.1 kHz.
        let expected = 44_100.0 * 8.0 / 1000.0 / (100.0 * 1152.0 / 44_100.0);
        assert!((kbps - expected).abs() < 1e-9);
        assert!(codec::average_kbps(info, &Frames::new()).is_none());
    }

    #[test]
    fn long_marked_ranges_ask_before_a_paste_replaces_them() {
        let format = Info::test(44_100, 2);
        // Exactly ten seconds of frames (rounded down) is the ordinary
        // corrected-take edit; anything past ten seconds asks first.
        let exactly_ten = (REPLACE_ASK_SECONDS * f64::from(format.rate()) / format.samples() as f64)
            .floor() as usize;
        assert!(!replace_needs_confirm(exactly_ten, format));
        assert!(replace_needs_confirm(exactly_ten + 1, format));
    }

    #[test]
    fn boundary_ask_applies_only_where_a_cue_point_can_sit() {
        let titles = vec![marker(0, "A"), marker(100, "B")];
        // A boundary inside the audio, with cue points already present.
        assert!(boundary_ask_wanted(&titles, 50, 200));
        // A cue point already sits exactly there.
        assert!(!boundary_ask_wanted(&titles, 100, 200));
        // The boundary is the end of the timeline: no track would follow.
        assert!(!boundary_ask_wanted(&titles, 50, 50));
        // No cue points yet: dialog combining is never asked.
        assert!(!boundary_ask_wanted(&[], 50, 200));
    }

    #[test]
    fn jump_dialog_starts_at_the_playhead_or_the_title() {
        let format = Info::test(44_100, 2);
        let titles = vec![marker(0, "A"), marker(100, "B")];
        // At a title boundary: the t number.
        assert_eq!(jump_initial_text(&titles, format, None, 100), "t2");
        // Right after a jump to title B the anchor still answers t2, even
        // though the playhead has moved a few frames into the title.
        assert_eq!(jump_initial_text(&titles, format, Some(100), 105), "t2");
        // Mid-title with no anchor: the playhead's own time.
        assert_eq!(
            jump_initial_text(&titles, format, None, 105),
            super::time_text(format, 105)
        );
    }
}
