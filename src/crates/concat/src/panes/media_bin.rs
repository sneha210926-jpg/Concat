// SPDX-License-Identifier: AGPL-3.0-or-later
// SPDX-FileCopyrightText: 2026 Jareer Abdullah

//! The media bin: the project's files as cards, filtered, sorted and
//! selected.
//!
//! The bin owns what is the window's about the media and not the
//! document's: the integer row Slint knows each item by, the selection,
//! the filter and the sort, and the card artwork. The peaks and
//! filmstrips are not here: the lanes draw them too, so they stay on the
//! controller's art store. An import probes on a worker and comes back
//! as [`MediaMsg::Imported`], one batch of `AddMedia` commands.

use std::collections::{hash_map::DefaultHasher, BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use concat_doc::commands::Command;
use concat_doc::model::{self, Media, MediaId, MediaOrigin, Model};
use concat_host::media::{self, MediaSummary};

use crate::doc_view;

use crate::format::{WAVE_FLOOR, wave_path};
use crate::host::{probe_error, spawn_in_project};
use crate::i18n::{t, tf};
use crate::panes::Msg;
use crate::studio::Studio;
use crate::ui::{MediaFilter, MediaFolderData, MediaItemData, MediaKind};

/// Everything that can happen to the bin.
#[derive(Clone, Debug)]
pub enum MediaMsg {
    FilterChanged(MediaFilter),
    /// 0 added, 1 name, 2 kind.
    SortChanged(i32),
    /// A card clicked, by its row. `toggle` (Ctrl/Cmd) adds or removes
    /// one card; `range` (Shift) selects from the anchor to this card in
    /// the visible order (#696).
    Select {
        row: i32,
        toggle: bool,
        range: bool,
    },
    /// A marquee closed over the grid: the block of cells it caught.
    Band {
        columns: i32,
        from_col: i32,
        to_col: i32,
        from_row: i32,
        to_row: i32,
        additive: bool,
    },
    /// The bin took a press: Ctrl+A should select its cards (#696).
    Focused,
    /// Every visible card, for Ctrl+A while the bin has focus (#696).
    SelectAll,
    Remove(i32),
    RemoveSelected,
    /// Files picked or dropped by the platform.
    Import(Vec<PathBuf>),
    /// The one folder selected by the Import Folder control.
    ImportFolder(PathBuf),
    /// Re-scan the last imported folder for new, removed, or moved assets.
    RefreshFolder,
    /// The virtual folder selected in the Media Bin; empty means all folders.
    FolderChanged(String),
    /// A background folder scan is complete.
    FolderImported(FolderScan),
    /// A regular file import's worker is done probing.
    Imported(Vec<Result<MediaSummary, String>>),
    /// Everything selected goes on the timeline at the playhead.
    AddSelectedAtPlayhead,
}

/// One card of the bin: a file of the document, and its id as the panels
/// hold it. Reads as the file it is.
#[derive(Clone)]
pub struct Card<'a> {
    pub id: String,
    pub media: MediaId,
    pub item: &'a Media,
}

impl std::ops::Deref for Card<'_> {
    type Target = Media;
    fn deref(&self) -> &Media {
        self.item
    }
}

/// The bin's state.
pub struct MediaBin {
    /// Slint's rows are integers; the document's ids are strings. Assigned
    /// once per id and never reused, so a payload in flight names the row it
    /// was dragged from.
    rows: HashMap<String, i32>,
    next_row: i32,
    pub selected: HashSet<String>,
    /// The last plain or toggled click: Shift+click selects from here
    /// through the card in the visible order (#696).
    anchor: Option<String>,
    pub filter: MediaFilter,
    /// The source folder the Media Bin is narrowed to, empty for all folders.
    pub selected_folder: String,
    /// The folder the person last imported; Refresh scans this folder again.
    pub(crate) import_root: Option<PathBuf>,
    /// File identity hints from the last scan, used to recognise renames/moves.
    folder_fingerprints: HashMap<String, FileFingerprint>,
    /// 0 = Added, 1 = Name, 2 = Kind
    pub sort: usize,
    /// The cards' pictures by media id.
    pub thumbs: HashMap<String, slint::Image>,
    /// A card's waveform path by media id, with the peaks it was drawn
    /// from and the duration it spans: the rows are rebuilt on every
    /// publish, thirty times a second in playback, and the path is the
    /// one expensive line of a row.
    waves: std::cell::RefCell<HashMap<String, (usize, f32, slint::SharedString)>>,
}

impl Default for MediaBin {
    fn default() -> Self {
        Self {
            rows: HashMap::new(),
            next_row: 1,
            selected: HashSet::new(),
            anchor: None,
            filter: MediaFilter::All,
            selected_folder: String::new(),
            import_root: None,
            folder_fingerprints: HashMap::new(),
            sort: 0,
            thumbs: HashMap::new(),
            waves: Default::default(),
        }
    }
}

impl MediaBin {
    /// Applies one message. The studio is the rest of the window; while
    /// this runs the studio's copy of the pane is a blank it must not read.
    pub fn update(&mut self, msg: MediaMsg, studio: &mut Studio) {
        match msg {
            MediaMsg::FilterChanged(filter) => self.filter = filter,
            MediaMsg::SortChanged(index) => self.sort = (index.max(0) as usize).min(2),
            MediaMsg::FolderChanged(path) => self.selected_folder = path,
            MediaMsg::Select { row, toggle, range } => {
                let Some(id) = self
                    .by_row(studio.committed(), row)
                    .map(|item| item.id.clone())
                else {
                    return;
                };
                studio.media_focused = true;
                self.select(studio.committed(), id.clone(), toggle, range);
                // A plain click shows a picture on the monitor, or plays a
                // sound, without putting it on the timeline.
                if !toggle && !range {
                    studio.preview_media(&id, row);
                }
            }
            MediaMsg::Band {
                columns,
                from_col,
                to_col,
                from_row,
                to_row,
                additive,
            } => {
                studio.media_focused = true;
                self.selected = self.band(
                    studio.committed(),
                    columns,
                    (from_col, to_col),
                    (from_row, to_row),
                    additive,
                );
            }
            MediaMsg::Focused => studio.media_focused = true,
            MediaMsg::SelectAll => {
                studio.media_focused = true;
                self.selected = self
                    .visible(studio.committed())
                    .into_iter()
                    .map(|item| item.id.clone())
                    .collect();
            }
            MediaMsg::Remove(row) => {
                if let Some((id, media)) = self
                    .by_row(studio.committed(), row)
                    .map(|item| (item.id.clone(), item.media))
                {
                    self.selected.remove(&id);
                    studio.apply(Command::RemoveMedia { media });
                }
            }
            MediaMsg::RemoveSelected => {
                let doomed: Vec<String> = self.selected.drain().collect();
                if doomed.is_empty() {
                    return;
                }
                studio.apply(Command::Batch {
                    commands: doomed
                        .iter()
                        .filter_map(|id| doc_view::parse::<MediaId>(id))
                        .map(|media| Command::RemoveMedia { media })
                        .collect(),
                });
            }
            MediaMsg::Import(paths) => {
                if paths.is_empty() || studio.session.is_none() {
                    return;
                }
                spawn_in_project(
                    move || {
                        expand_import_paths(paths)
                            .into_iter()
                            .map(|path| match path {
                                Ok(path) => media::probe(&path.to_string_lossy()),
                                Err(error) => Err(error),
                            })
                            .collect::<Vec<_>>()
                    },
                    |studio, _, _, results| studio.handle(Msg::Media(MediaMsg::Imported(results))),
                );
            }
            MediaMsg::ImportFolder(root) => {
                if studio.session.is_none() {
                    return;
                }
                if self.import_root.as_deref() != Some(root.as_path()) {
                    self.folder_fingerprints.clear();
                }
                self.import_root = Some(root.clone());
                self.selected_folder.clear();
                spawn_in_project(
                    move || scan_folder(root),
                    |studio, _, _, result| studio.handle(Msg::Media(MediaMsg::FolderImported(result))),
                );
            }
            MediaMsg::RefreshFolder => {
                if studio.session.is_none() {
                    return;
                }
                let Some(root) = self.import_root.clone() else {
                    studio.notify(&t("mediaBin.refreshNeedsFolder"), true);
                    return;
                };
                spawn_in_project(
                    move || scan_folder(root),
                    |studio, _, _, result| studio.handle(Msg::Media(MediaMsg::FolderImported(result))),
                );
            }
            MediaMsg::FolderImported(scan) => {
                let scanned_paths: HashSet<String> = scan
                    .files
                    .iter()
                    .map(|file| path_key(&file.path))
                    .collect();
                let existing: HashMap<String, MediaId> = cards(studio.committed())
                    .filter(|card| card.origin.is_none() && !card.path.is_empty())
                    .map(|card| (path_key(Path::new(&card.path)), card.media))
                    .collect();

                // If an old file vanished from the tree but a new file has the
                // same size, timestamps and sampled bytes, treat it as a move
                // or rename. UpdateMediaPath keeps every timeline reference.
                let mut moved_candidates: HashMap<FileFingerprint, Vec<(String, MediaId)>> =
                    HashMap::new();
                for (old_path, fingerprint) in &self.folder_fingerprints {
                    if scanned_paths.contains(old_path) || Path::new(old_path).exists() {
                        continue;
                    }
                    if let Some(media_id) = existing.get(old_path) {
                        moved_candidates
                            .entry(fingerprint.clone())
                            .or_default()
                            .push((old_path.clone(), *media_id));
                    }
                }

                let mut next_fingerprints = HashMap::new();
                let mut commands = Vec::new();
                let mut failures = scan.failures;
                let mut added = 0usize;
                let mut moved = 0usize;
                for file in scan.files {
                    let key = path_key(&file.path);
                    next_fingerprints.insert(key.clone(), file.fingerprint.clone());
                    let summary = match file.summary {
                        Ok(summary) => summary,
                        Err(error) => {
                            failures.push(error);
                            continue;
                        }
                    };
                    if existing.contains_key(&key) {
                        continue;
                    }
                    let matches = moved_candidates.get(&file.fingerprint);
                    if let Some(matches) = matches.filter(|matches| matches.len() == 1) {
                        let (old_path, media_id) = &matches[0];
                        if !Path::new(old_path).exists() {
                            commands.push(Command::UpdateMediaPath {
                                media: *media_id,
                                path: summary.path.clone(),
                            });
                            moved += 1;
                            continue;
                        }
                    }
                    commands.push(Command::AddMedia {
                        media: summary.to_new_media(),
                    });
                    added += 1;
                }

                // Do not discard the last known file identities when the root
                // itself is unavailable (for example, an unplugged drive).
                if scan.root.is_dir() {
                    self.folder_fingerprints = next_fingerprints;
                }
                if !commands.is_empty() {
                    studio.apply(Command::Batch { commands });
                }
                if added > 0 || moved > 0 {
                    studio.notify(
                        &tf("mediaBin.folderRefreshDone", &[&added, &moved]),
                        false,
                    );
                } else if let Some(error) = failures.first() {
                    studio.notify(&probe_error(error), true);
                } else {
                    studio.notify(&t("mediaBin.folderRefreshNoChanges"), false);
                }
                if failures.len() > 1 {
                    studio.notify(
                        &tf("mediaBin.folderRefreshWarnings", &[&failures.len()]),
                        true,
                    );
                }
            }
            MediaMsg::Imported(results) => {
                let mut commands = Vec::new();
                let mut failures = Vec::new();
                for result in results {
                    match result {
                        Ok(summary) => commands.push(Command::AddMedia {
                            media: summary.to_new_media(),
                        }),
                        Err(error) => failures.push(error),
                    }
                }
                let added = commands.len();
                if !commands.is_empty() {
                    studio.apply(Command::Batch { commands });
                }
                if let Some(error) = failures.first() {
                    studio.notify(&probe_error(error), true);
                } else if added > 0 {
                    studio.notify(
                        &if added == 1 {
                            t("mediaBin.importedOneFile")
                        } else {
                            tf("mediaBin.importedFiles", &[&added])
                        },
                        false,
                    );
                }
            }
            MediaMsg::AddSelectedAtPlayhead => {
                // Onto the timeline: the monitor goes back to it.
                studio.close_source();
                let media: Vec<MediaId> = cards(studio.committed())
                    .filter(|item| self.selected.contains(&item.id))
                    .map(|item| item.media)
                    .collect();
                // One after another on one lane, as one step - not each at
                // the playhead on a lane of its own, which stacked them.
                let start = doc_view::tick(f64::from(studio.playhead.max(0.0)));
                studio.apply(Command::AddClipsInSequence {
                    media,
                    lane: None,
                    start,
                    ripple: false,
                });
            }
        }
    }

    /// Stops carrying the previous project's source folder into the next.
    pub fn reset_folder_import(&mut self) {
        self.import_root = None;
        self.folder_fingerprints.clear();
        self.selected_folder.clear();
    }

    /// Gives every media item the integer row Slint knows it by. New items
    /// get the next number; nothing is ever renumbered.
    pub fn assign_rows(&mut self, doc: &Model) {
        for id in doc.media.ids() {
            let id = id.to_string();
            if !self.rows.contains_key(&id) {
                self.rows.insert(id, self.next_row);
                self.next_row += 1;
            }
        }
    }

    /// The item Slint's row names, if it is still in the project.
    pub fn by_row<'a>(&self, doc: &'a Model, row: i32) -> Option<Card<'a>> {
        let id = self.rows.iter().find(|(_, held)| **held == row)?.0;
        card(doc, id)
    }

    /// The row an id is shown at, for a message that names rows.
    pub fn row_of(&self, id: &str) -> Option<i32> {
        self.rows.get(id).copied()
    }

    /// Whether the filter lets an item through. The Media shelves, "All
    /// media" included, are the imports: a file the editor made is on its
    /// origin's shelf under Generated and nowhere else, so a read-aloud
    /// voice is not also the fifth thing under Audio.
    fn shows(filter: MediaFilter, item: &Media) -> bool {
        let imported = item.origin.is_none();
        match filter {
            MediaFilter::All => imported,
            MediaFilter::Video => imported && item.kind == model::MediaKind::Video,
            MediaFilter::Audio => imported && item.kind == model::MediaKind::Audio,
            MediaFilter::Images => imported && item.kind == model::MediaKind::Image,
            MediaFilter::Speech => item.origin == Some(MediaOrigin::Speech),
            MediaFilter::Processed => item.origin == Some(MediaOrigin::Processed),
        }
    }

    /// A click: one card, a Ctrl/Cmd toggle, or a Shift range from the
    /// anchor through this card in the visible order (#696).
    fn select(&mut self, doc: &Model, id: String, toggle: bool, range: bool) {
        if range {
            let visible = self.visible(doc);
            let anchor = self
                .anchor
                .as_ref()
                .and_then(|anchor| visible.iter().position(|item| item.id == *anchor));
            let here = visible.iter().position(|item| item.id == id);
            if let (Some(a), Some(b)) = (anchor, here) {
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                let slice = &visible[lo..=hi];
                self.selected = slice.iter().map(|item| item.id.clone()).collect();
                return;
            }
            // No usable anchor: fall through as a plain click.
        }
        if toggle {
            if !self.selected.remove(&id) {
                self.selected.insert(id.clone());
            }
            self.anchor = Some(id);
        } else {
            self.selected.clear();
            self.selected.insert(id.clone());
            self.anchor = Some(id);
        }
    }

    /// A marquee closed over the grid, as the block of cells it caught. The
    /// walk is over the visible order, because that is what the grid was
    /// laid out from (#696).
    fn band(
        &self,
        doc: &Model,
        columns: i32,
        (from_col, to_col): (i32, i32),
        (from_row, to_row): (i32, i32),
        additive: bool,
    ) -> HashSet<String> {
        let mut next = if additive {
            self.selected.clone()
        } else {
            HashSet::new()
        };
        let columns = columns.max(1);
        for (cell, item) in (0..).zip(self.visible(doc)) {
            let (row, col) = (cell / columns, cell % columns);
            if row >= from_row && row <= to_row && col >= from_col && col <= to_col {
                next.insert(item.id.clone());
            }
        }
        next
    }

    /// The items the bin shows, filtered and in the chosen order.
    fn visible<'a>(&self, doc: &'a Model) -> Vec<Card<'a>> {
        let selected_folder = Path::new(&self.selected_folder);
        let mut visible: Vec<Card<'a>> = cards(doc)
            .filter(|item| Self::shows(self.filter, item))
            .filter(|item| {
                // Generated media has no source-library folder, so keep it
                // on its existing Generated shelf regardless of this view.
                item.origin.is_some()
                    || self.selected_folder.is_empty()
                    || Path::new(&item.path)
                        .parent()
                        .is_some_and(|parent| parent.starts_with(selected_folder))
            })
            .collect();
        match self.sort {
            // Added: the import order, as the document keeps it.
            0 => {}
            1 => visible.sort_by_key(|item| item.name.to_lowercase()),
            // Video, then audio, then stills; each by name.
            2 => visible.sort_by(|a, b| {
                let rank = |kind: &model::MediaKind| match kind {
                    model::MediaKind::Video => 0,
                    model::MediaKind::Audio => 1,
                    model::MediaKind::Image => 2,
                    model::MediaKind::Unknown(_) => 3,
                };
                rank(&a.kind)
                    .cmp(&rank(&b.kind))
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            }),
            _ => {}
        }
        visible
    }

    /// Source folders in the bin, reconstructed from the paths already kept
    /// in the project. Each directory's count includes media in its children,
    /// so selecting a parent includes its whole subtree.
    pub fn folder_rows(&self, studio: &Studio) -> Vec<MediaFolderData> {
        let doc = studio.committed();
        let parents: Vec<PathBuf> = cards(doc)
            .filter(|item| item.origin.is_none() && !item.path.is_empty())
            .filter_map(|item| Path::new(&item.path).parent().map(Path::to_path_buf))
            .collect();
        if parents.is_empty() {
            return Vec::new();
        }

        let common = common_ancestor(&parents);
        let mut counts: BTreeMap<PathBuf, usize> = BTreeMap::new();
        if let Some(root) = common.as_deref() {
            for parent in &parents {
                let mut directory = parent.as_path();
                loop {
                    if !directory.starts_with(root) {
                        break;
                    }
                    *counts.entry(directory.to_path_buf()).or_default() += 1;
                    if directory == root {
                        break;
                    }
                    let Some(up) = directory.parent() else {
                        break;
                    };
                    if up == directory {
                        break;
                    }
                    directory = up;
                }
            }
        } else {
            // Assets from unrelated roots (for example, different Windows
            // drives) remain as a flat list instead of listing drive ancestry.
            for parent in &parents {
                *counts.entry(parent.clone()).or_default() += 1;
            }
        }

        let mut folders: Vec<MediaFolderData> = counts
            .into_iter()
            .map(|(path, count)| {
                let depth = common
                    .as_deref()
                    .and_then(|root| path.strip_prefix(root).ok())
                    .map_or(0, |relative| relative.components().count() as i32);
                let label = if common.is_none() {
                    path.display().to_string()
                } else {
                    path.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string())
                };
                MediaFolderData {
                    path: path.to_string_lossy().into_owned().into(),
                    label: label.into(),
                    depth,
                    count: count as i32,
                    selected: self.selected_folder == path.to_string_lossy().to_string(),
                }
            })
            .collect();
        let components = |path: &str| {
            Path::new(path)
                .components()
                .map(|part| part.as_os_str().to_string_lossy().to_lowercase())
                .collect::<Vec<_>>()
        };
        folders.sort_by(|a, b| components(a.path.as_str()).cmp(&components(b.path.as_str())));
        folders
    }

    /// The cards, as Slint shows them.
    pub fn rows(&self, studio: &Studio) -> Vec<MediaItemData> {
        self.visible(studio.committed())
            .into_iter()
            .map(|item| {
                // A card is a couple of hundred pixels: sixty-four bars,
                // each three quarters of its pitch, is what reads best at
                // that size - fuller than a lane's candles, on purpose.
                let duration = item.length.map_or(0.0, doc_view::len_secs) as f32;
                let wave = match studio.peaks.get(&item.id) {
                    Some(peaks) if item.kind == model::MediaKind::Audio => {
                        let drawn_from = std::sync::Arc::as_ptr(peaks) as usize;
                        let mut waves = self.waves.borrow_mut();
                        match waves.get(&item.id) {
                            Some((from, span, path))
                                if *from == drawn_from && *span == duration =>
                            {
                                path.clone()
                            }
                            _ => {
                                let path: slint::SharedString =
                                    wave_path(peaks, 0.0, duration, 64, 0.75, WAVE_FLOOR)
                                        .as_str()
                                        .into();
                                waves.insert(item.id.clone(), (drawn_from, duration, path.clone()));
                                path
                            }
                        }
                    }
                    _ => slint::SharedString::default(),
                };
                MediaItemData {
                    id: *self.rows.get(&item.id).unwrap_or(&0),
                    name: display_media_name(self.import_root.as_deref(), item).into(),
                    kind: media_kind_of(&item.kind),
                    duration,
                    format: std::path::Path::new(&item.path)
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .map(|extension| extension.to_ascii_lowercase())
                        .unwrap_or_default()
                        .into(),
                    thumbnail: self.thumbs.get(&item.id).cloned().unwrap_or_default(),
                    wave,
                    selected: self.selected.contains(&item.id),
                    preparing: concat_host::proxy::progress(&item.path).unwrap_or(-1.0),
                }
            })
            .collect()
    }
}


/// A small fingerprint is enough to recognise a moved/renamed file without
/// reading a multi-gigabyte video in full.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FileFingerprint {
    length: u64,
    modified_ns: u128,
    sample_hash: u64,
}

#[derive(Clone, Debug)]
struct FolderFile {
    path: PathBuf,
    fingerprint: FileFingerprint,
    summary: Result<MediaSummary, String>,
}

#[derive(Clone, Debug)]
/// The result of scanning the remembered folder for media.
pub struct FolderScan {
    root: PathBuf,
    files: Vec<FolderFile>,
    failures: Vec<String>,
}

fn scan_folder(root: PathBuf) -> FolderScan {
    let mut files = Vec::new();
    let mut failures = Vec::new();
    for entry in expand_import_paths(vec![root.clone()]) {
        let path = match entry {
            Ok(path) => path,
            Err(error) => {
                failures.push(error);
                continue;
            }
        };
        let fingerprint = match file_fingerprint(&path) {
            Ok(fingerprint) => fingerprint,
            Err(error) => {
                failures.push(error);
                continue;
            }
        };
        let summary = media::probe(&path.to_string_lossy());
        files.push(FolderFile {
            path,
            fingerprint,
            summary,
        });
    }
    FolderScan {
        root,
        files,
        failures,
    }
}

fn file_fingerprint(path: &Path) -> Result<FileFingerprint, String> {
    let mut file = std::fs::File::open(path)
        .map_err(|error| format!("could not inspect {}: {error}", path.display()))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("could not inspect {}: {error}", path.display()))?;
    let length = metadata.len();
    let modified_ns = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());

    let mut hasher = DefaultHasher::new();
    let mut sample = [0u8; 32 * 1024];
    let read = file
        .read(&mut sample)
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    sample[..read].hash(&mut hasher);
    if length > sample.len() as u64 {
        file.seek(SeekFrom::End(-(sample.len() as i64)))
            .map_err(|error| format!("could not seek {}: {error}", path.display()))?;
        let read = file
            .read(&mut sample)
            .map_err(|error| format!("could not read {}: {error}", path.display()))?;
        sample[..read].hash(&mut hasher);
    }
    Ok(FileFingerprint {
        length,
        modified_ns,
        sample_hash: hasher.finish(),
    })
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase()
}

fn display_media_name(root: Option<&Path>, item: &Media) -> String {
    let path = Path::new(&item.path);
    if let Some(root) = root {
        if let Ok(relative) = path.strip_prefix(root) {
            return relative.to_string_lossy().replace('\\', " › ").replace('/', " › ");
        }
    }
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| item.name.clone())
}

/// Walks a selected folder recursively, skips unsupported files and does not
/// follow symbolic links or special filesystem entries.
fn expand_import_paths(paths: Vec<PathBuf>) -> Vec<Result<PathBuf, String>> {
    let mut expanded = Vec::new();
    let mut seen_files = HashSet::new();
    let mut visited_dirs = HashSet::new();
    for path in paths {
        match std::fs::metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {
                let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                if visited_dirs.insert(canonical) {
                    collect_directory(&path, &mut visited_dirs, &mut seen_files, &mut expanded);
                }
            }
            Ok(_) if is_supported_media_file(&path) => {
                if seen_files.insert(path.clone()) {
                    expanded.push(Ok(path));
                }
            }
            Ok(_) => {}
            Err(error) => expanded.push(Err(format!("could not open {}: {error}", path.display()))),
        }
    }
    expanded
}

fn collect_directory(
    directory: &Path,
    visited_dirs: &mut HashSet<PathBuf>,
    seen_files: &mut HashSet<PathBuf>,
    output: &mut Vec<Result<PathBuf, String>>,
) {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) => {
            output.push(Err(format!("could not read folder {}: {error}", directory.display())));
            return;
        }
    };
    let mut entries: Vec<_> = entries.collect();
    entries.sort_by_key(|entry| {
        entry
            .as_ref()
            .map(|entry| entry.file_name().to_string_lossy().to_lowercase())
            .unwrap_or_default()
    });
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                output.push(Err(format!("could not list folder {}: {error}", directory.display())));
                continue;
            }
        };
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) => {
                output.push(Err(format!("could not inspect {}: {error}", path.display())));
                continue;
            }
        };
        if file_type.is_dir() {
            let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if visited_dirs.insert(canonical) {
                collect_directory(&path, visited_dirs, seen_files, output);
            }
        } else if file_type.is_file() && is_supported_media_file(&path) && seen_files.insert(path.clone()) {
            output.push(Ok(path));
        }
    }
}

fn is_supported_media_file(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|extension| extension.to_str()) else {
        return false;
    };
    crate::IMPORT_MEDIA_EXTENSIONS
        .iter()
        .any(|known| extension.eq_ignore_ascii_case(known))
}

/// The deepest directory every media parent belongs to. `None` means
/// the assets span unrelated roots (for example, different Windows drives).
fn common_ancestor(paths: &[PathBuf]) -> Option<PathBuf> {
    let mut common = paths.first()?.clone();
    for path in paths.iter().skip(1) {
        while !path.starts_with(&common) {
            if !common.pop() {
                return None;
            }
        }
    }
    Some(common)
}

/// The document's kind as the card's. A kind a later build wrote shows
/// as a video, the card that says least about it.
fn media_kind_of(kind: &model::MediaKind) -> MediaKind {
    match kind {
        model::MediaKind::Video | model::MediaKind::Unknown(_) => MediaKind::Video,
        model::MediaKind::Audio => MediaKind::Audio,
        model::MediaKind::Image => MediaKind::Image,
    }
}

/// Every file of the bin as a card, in the order they came in.
fn cards(doc: &Model) -> impl Iterator<Item = Card<'_>> {
    doc.media.iter().map(|(media, item)| Card {
        id: media.to_string(),
        media,
        item,
    })
}

/// The card of the file an id the panels hold names.
fn card<'a>(doc: &'a Model, id: &str) -> Option<Card<'a>> {
    let media: MediaId = doc_view::parse(id)?;
    let item = doc_view::media(doc, media)?;
    Some(Card {
        id: media.to_string(),
        media,
        item,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc_view::bench::Bench;
    use model::MediaKind as Kind;

    /// A bin of four files, each named, and their ids by the short names
    /// the tests use: v1 Zebra.mp4, a1 alpha.wav, i1 Mid.png, v2 apple.mov.
    struct Bin {
        bench: Bench,
        ids: Vec<(&'static str, String)>,
    }

    impl Bin {
        fn doc(&self) -> &Model {
            self.bench.doc()
        }

        /// The id a short name stands for.
        fn id(&self, short: &str) -> String {
            self.ids
                .iter()
                .find(|(name, _)| *name == short)
                .map(|(_, id)| id.clone())
                .unwrap_or_else(|| short.to_owned())
        }

        fn add(
            &mut self,
            short: &'static str,
            name: &str,
            kind: Kind,
            origin: Option<MediaOrigin>,
        ) {
            let media = Media {
                path: format!("/media/{name}"),
                name: name.to_owned(),
                has_sound: kind != Kind::Image,
                kind,
                origin,
                ..Media::default()
            };
            let id = self
                .bench
                .apply(&Command::AddMedia { media })
                .created
                .and_then(|id| id.typed::<MediaId>())
                .expect("added");
            self.ids.push((short, id.to_string()));
        }

        fn remove(&mut self, short: &str) {
            let media = doc_view::parse(&self.id(short)).expect("an id");
            self.bench.apply(&Command::RemoveMedia { media });
        }
    }

    fn project() -> Bin {
        let mut bin = Bin {
            bench: Bench::new(),
            ids: Vec::new(),
        };
        for (short, name, kind) in [
            ("v1", "Zebra.mp4", Kind::Video),
            ("a1", "alpha.wav", Kind::Audio),
            ("i1", "Mid.png", Kind::Image),
            ("v2", "apple.mov", Kind::Video),
        ] {
            bin.add(short, name, kind, None);
        }
        bin
    }

    #[test]
    fn rows_are_assigned_once_and_never_reused() {
        let mut bin = MediaBin::default();
        let mut project = project();
        bin.assign_rows(project.doc());
        let zebra = bin.by_row(project.doc(), 1).expect("row 1").id;
        assert_eq!(zebra, project.id("v1"));
        // The first item goes; its row goes with it and is never given out
        // again, so a payload in flight cannot name the wrong file.
        project.remove("v1");
        bin.assign_rows(project.doc());
        assert!(bin.by_row(project.doc(), 1).is_none());
        project.add("v3", "new.mp4", Kind::Video, None);
        bin.assign_rows(project.doc());
        assert_eq!(
            bin.by_row(project.doc(), 5).expect("a new row").id,
            project.id("v3")
        );
        assert!(bin.by_row(project.doc(), 0).is_none(), "zero names nothing");
        assert!(bin.by_row(project.doc(), -7).is_none());
    }

    #[test]
    fn a_filter_and_a_sort_shape_the_visible_list() {
        let mut bin = MediaBin::default();
        let project = project();
        bin.filter = MediaFilter::Video;
        bin.sort = 1;
        let names: Vec<String> = bin
            .visible(project.doc())
            .iter()
            .map(|item| item.name.clone())
            .collect();
        assert_eq!(names, ["apple.mov", "Zebra.mp4"], "by name, case aside");
        bin.filter = MediaFilter::All;
        bin.sort = 2;
        let names: Vec<String> = bin
            .visible(project.doc())
            .iter()
            .map(|item| item.name.clone())
            .collect();
        assert_eq!(names, ["apple.mov", "Zebra.mp4", "alpha.wav", "Mid.png"]);
        bin.sort = 99;
        assert_eq!(
            bin.visible(project.doc()).len(),
            4,
            "an unknown sort keeps the order"
        );
    }

    #[test]
    fn a_generated_voice_is_on_its_own_shelf_and_no_other() {
        let mut bin = MediaBin::default();
        let mut project = project();
        project.add("s1", "Voice 1.wav", Kind::Audio, Some(MediaOrigin::Speech));
        let names = |bin: &MediaBin| -> Vec<String> {
            bin.visible(project.doc())
                .iter()
                .map(|item| item.name.clone())
                .collect()
        };
        // Not under All media, not under Audio, though it is audio.
        bin.filter = MediaFilter::All;
        assert_eq!(names(&bin).len(), 4, "the imports, and only them");
        bin.filter = MediaFilter::Audio;
        assert_eq!(names(&bin), ["alpha.wav"]);
        bin.filter = MediaFilter::Speech;
        assert_eq!(names(&bin), ["Voice 1.wav"]);
        // A marquee on the Speech shelf walks the Speech shelf.
        let caught = bin.band(project.doc(), 3, (0, 2), (0, 0), false);
        assert_eq!(caught.len(), 1);
        assert!(caught.contains(&project.id("s1")));
        // Rows are minted for it like any other, so a drag can name it.
        bin.assign_rows(project.doc());
        assert_eq!(
            bin.by_row(project.doc(), 5).expect("row 5").id,
            project.id("s1")
        );
    }

    #[test]
    fn a_click_toggles_only_when_asked() {
        let mut bin = MediaBin::default();
        let project = project();
        let id = |short: &str| project.id(short);
        bin.select(project.doc(), id("a1"), false, false);
        bin.select(project.doc(), id("v1"), false, false);
        assert_eq!(bin.selected.len(), 1);
        assert!(bin.selected.contains(&id("v1")));
        bin.select(project.doc(), id("a1"), true, false);
        assert_eq!(bin.selected.len(), 2);
        bin.select(project.doc(), id("a1"), true, false);
        assert!(!bin.selected.contains(&id("a1")));
    }

    #[test]
    fn shift_click_selects_a_range_in_visible_order() {
        let mut bin = MediaBin::default();
        let project = project();
        let id = |short: &str| project.id(short);
        // Added order: v1, a1, i1, v2. Anchor on v1, Shift on i1 → those three.
        bin.select(project.doc(), id("v1"), false, false);
        bin.select(project.doc(), id("i1"), false, true);
        assert_eq!(bin.selected.len(), 3);
        assert!(
            bin.selected.contains(&id("v1"))
                && bin.selected.contains(&id("a1"))
                && bin.selected.contains(&id("i1"))
        );
        // Sorted by name: alpha.wav, apple.mov, Mid.png, Zebra.mp4.
        // Anchor alpha → Mid includes apple between them.
        bin.sort = 1;
        bin.select(project.doc(), id("a1"), false, false);
        bin.select(project.doc(), id("i1"), false, true);
        assert_eq!(bin.selected.len(), 3);
        assert!(
            bin.selected.contains(&id("a1"))
                && bin.selected.contains(&id("v2"))
                && bin.selected.contains(&id("i1"))
        );
        assert!(!bin.selected.contains(&id("v1")));
    }

    #[test]
    fn a_band_walks_the_visible_grid_and_survives_zero_columns() {
        let mut bin = MediaBin::default();
        let project = project();
        let id = |short: &str| project.id(short);
        // Two columns over all four: rows are (v1 a1) (i1 v2).
        let caught = bin.band(project.doc(), 2, (1, 1), (0, 1), false);
        assert_eq!(caught.len(), 2);
        assert!(caught.contains(&id("a1")) && caught.contains(&id("v2")));
        // Zero or negative columns is one column, not a division by zero.
        let caught = bin.band(project.doc(), 0, (0, 0), (0, 3), false);
        assert_eq!(caught.len(), 4);
        let caught = bin.band(project.doc(), -3, (0, 0), (5, 9), false);
        assert!(caught.is_empty(), "rows past the end catch nothing");
        // Additive keeps what was there; a filter changes the walk.
        bin.selected.insert("x".into());
        bin.filter = MediaFilter::Images;
        let caught = bin.band(project.doc(), 1, (0, 0), (0, 0), true);
        assert_eq!(caught.len(), 2);
        assert!(caught.contains(&id("i1")) && caught.contains("x"));
        // Sort by name: alpha.wav, apple.mov, Mid.png, Zebra.mp4 → cell 1 is apple.
        bin.filter = MediaFilter::All;
        bin.sort = 1;
        let caught = bin.band(project.doc(), 1, (0, 0), (1, 1), false);
        assert_eq!(caught.len(), 1);
        assert!(caught.contains(&id("v2")), "{caught:?}");
    }
}
