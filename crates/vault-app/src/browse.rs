//! Which part of the vault is on screen: a folder or a search, the selection,
//! and the map of assets.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
};

use vault_core::{
    index::{Entry, Index},
    layout::MAX_DATA,
    object::ObjectId,
};

/// More matches than this are not useful to scroll through.
const MAX_MATCHES: usize = 500;
/// Cells shown even when the vault needs fewer.
const MIN_CELLS: usize = 120;
/// Beyond this, each cell stands for several assets.
const MAX_CELLS: usize = 144;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub path: String,
    pub folder: bool,
    /// Bytes stored. For a folder, of everything inside it.
    pub size: u64,
    /// Size of the whole file, if only part of it is stored.
    pub unfinished: Option<u64>,
    pub files: usize,
    /// When it, or the newest thing inside it, was stored.
    pub added: i64,
}

impl Row {
    pub fn name(&self) -> &str {
        name(&self.path)
    }
}

pub fn name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cell {
    /// From 0 to 1.
    pub fill: f32,
    pub used: bool,
    pub lit: bool,
}

pub struct Map {
    pub cells: Vec<Cell>,
    /// How many assets each cell stands for.
    pub assets_per_cell: usize,
}

#[derive(Default)]
pub struct Browser {
    index: Arc<Index>,
    folder: String,
    query: String,
    rows: Vec<Row>,
    selected: BTreeSet<usize>,
    /// The row that was picked last, where the keyboard carries on.
    cursor: Option<usize>,
    /// The other end of a range.
    anchor: usize,
    /// Assets in the order they were stored, so that a file's are together.
    assets: Vec<ObjectId>,
}

impl Browser {
    /// Shows a newer version of the vault, staying in the same place if it is
    /// still there.
    pub fn set_index(&mut self, index: Arc<Index>) {
        self.assets = in_order(&index);
        self.index = index;
        while !self.folder.is_empty() && !self.is_folder(&self.folder) {
            self.folder = parent(&self.folder).to_owned();
        }
        self.list();
    }

    pub fn index(&self) -> &Arc<Index> {
        &self.index
    }

    pub fn folder(&self) -> &str {
        &self.folder
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }

    pub fn is_selected(&self, row: usize) -> bool {
        self.selected.contains(&row)
    }

    /// What is selected, leaving out anything inside another selected folder.
    pub fn chosen(&self) -> Vec<&Row> {
        let rows: Vec<&Row> = self.selected.iter().map(|i| &self.rows[*i]).collect();
        let folders: HashSet<&str> = rows
            .iter()
            .filter(|r| r.folder)
            .map(|r| r.path.as_str())
            .collect();
        let is_inside = |row: &&Row| {
            let slashes = row.path.match_indices('/');
            slashes
                .map(|(i, _)| &row.path[..i])
                .any(|f| folders.contains(f))
        };
        rows.into_iter().filter(|r| !is_inside(r)).collect()
    }

    pub fn chosen_paths(&self) -> Vec<String> {
        self.chosen().iter().map(|r| r.path.clone()).collect()
    }

    /// Selects only this row.
    pub fn select(&mut self, row: usize) {
        self.clear();
        self.toggle(row);
    }

    /// Adds a row to the selection, or takes it out.
    pub fn toggle(&mut self, row: usize) {
        if row < self.rows.len() {
            if !self.selected.remove(&row) {
                self.selected.insert(row);
            }
            self.cursor = Some(row);
            self.anchor = row;
        }
    }

    /// Selects everything from the last row picked to this one.
    pub fn extend(&mut self, row: usize) {
        if self.cursor.is_none() {
            return self.select(row);
        }
        if row < self.rows.len() {
            self.selected = (self.anchor.min(row)..=self.anchor.max(row)).collect();
            self.cursor = Some(row);
        }
    }

    pub fn select_all(&mut self) {
        self.selected = (0..self.rows.len()).collect();
        self.cursor = self.rows.len().checked_sub(1);
        self.anchor = 0;
    }

    pub fn clear(&mut self) {
        self.selected.clear();
        self.cursor = None;
        self.anchor = 0;
    }

    /// Goes to the folder that some entries are in, and selects them.
    pub fn reveal(&mut self, paths: &[String]) {
        let Some(first) = paths.first() else { return };
        self.open(parent(first));
        for path in paths {
            if let Some(row) = self.rows.iter().position(|r| r.path == *path) {
                self.toggle(row);
            }
        }
    }

    pub fn open(&mut self, folder: &str) {
        self.folder = folder.to_owned();
        self.query.clear();
        self.clear();
        self.list();
    }

    /// Goes up a folder, leaving the one we came from selected.
    pub fn up(&mut self) {
        let from = self.folder.clone();
        if !from.is_empty() {
            self.reveal(&[from]);
        }
    }

    /// Looks for a name anywhere below the current folder.
    pub fn search(&mut self, query: &str) {
        self.query = query.trim().to_owned();
        self.clear();
        self.list();
    }

    fn is_folder(&self, path: &str) -> bool {
        matches!(self.index.get(path), None | Some(Entry::Folder)) && self.index.is_used(path)
    }

    fn list(&mut self) {
        let selected: HashSet<String> = self
            .selected
            .iter()
            .map(|i| self.rows[*i].path.clone())
            .collect();
        let skip = match self.folder.len() {
            0 => 0,
            len => len + 1,
        };
        let query = self.query.to_lowercase();
        let mut rows: BTreeMap<&str, Row> = BTreeMap::new();
        for (path, entry) in self.index.under(&self.folder) {
            // Every folder below this one that the entry is in, then itself.
            let slashes = path[skip..].match_indices('/').map(|(i, _)| skip + i);
            for end in slashes.chain([path.len()]) {
                let shown = &path[..end];
                if query.is_empty() || name(shown).to_lowercase().contains(&query) {
                    let row = rows.entry(shown).or_insert_with(|| Row {
                        path: shown.to_owned(),
                        folder: true,
                        size: 0,
                        unfinished: None,
                        files: 0,
                        added: i64::MIN,
                    });
                    let (size, added) = match entry {
                        Entry::Folder => (0, i64::MIN),
                        Entry::File(file) => (file.size, file.added),
                        Entry::Partial(partial) => (partial.stored(), partial.added),
                    };
                    row.size += size;
                    row.added = row.added.max(added);
                    if *entry != Entry::Folder {
                        row.folder = end < path.len();
                        row.files += 1;
                    }
                    if let Entry::Partial(partial) = entry
                        && !row.folder
                    {
                        row.unfinished = Some(partial.size);
                    }
                }
                if query.is_empty() {
                    break;
                }
            }
        }
        self.rows = rows.into_values().collect();
        self.rows
            .sort_by_cached_key(|r| (!r.folder, r.name().to_lowercase(), r.path.clone()));
        if !query.is_empty() {
            self.rows.truncate(MAX_MATCHES);
        }
        let rows = self.rows.iter().enumerate();
        let still = rows.filter(|(_, r)| selected.contains(&r.path));
        self.selected = still.map(|(i, _)| i).collect();
        self.cursor = self.selected.last().copied();
        self.anchor = self.cursor.unwrap_or(0);
    }

    /// Folders directly inside `folder`, other than those in `without`.
    pub fn folders_in(&self, folder: &str, without: &[String]) -> Vec<String> {
        let mut inner = Self {
            index: self.index.clone(),
            ..Self::default()
        };
        inner.open(folder);
        let rows = inner.rows.into_iter().filter(|r| r.folder);
        let folders = rows.map(|r| r.path);
        folders.filter(|p| !without.contains(p)).collect()
    }

    fn entries_of(&self, path: &str) -> impl Iterator<Item = &Entry> {
        let own = self.index.get(path);
        own.into_iter()
            .chain(self.index.under(path).map(|(_, entry)| entry))
    }

    /// The assets that hold the selection.
    pub fn chosen_assets(&self) -> HashSet<ObjectId> {
        let chosen = self.chosen();
        let entries = chosen.iter().flat_map(|r| self.entries_of(&r.path));
        entries.flat_map(Entry::extents).map(|e| e.asset).collect()
    }

    /// Bytes on GitHub that removing the selection frees at once, and bytes
    /// that stay behind in assets shared with other files.
    pub fn freed_by_removing(&self) -> (u64, u64) {
        let mut used: HashMap<ObjectId, u64> = HashMap::new();
        for row in self.chosen() {
            for extent in self.entries_of(&row.path).flat_map(Entry::extents) {
                *used.entry(extent.asset).or_default() += extent.len;
            }
        }
        let (mut now, mut later) = (0, 0);
        for (id, bytes) in used {
            match self.index.asset(id) {
                Some(asset) if asset.live == bytes => now += asset.len,
                _ => later += bytes,
            }
        }
        (now, later)
    }

    /// Bytes stored on GitHub, including space left by removed files.
    pub fn stored(&self) -> u64 {
        self.index.assets().map(|(_, asset)| asset.len).sum()
    }

    /// The map, with the selection lit. While uploading, `arriving` holds how
    /// much of each new asset is done, and those are lit instead.
    pub fn map(&self, arriving: Option<&[f32]>) -> Map {
        let lit = match arriving {
            None => self.chosen_assets(),
            Some(_) => HashSet::new(),
        };
        let here = self.assets.iter().map(|id| {
            let live = self.index.asset(*id).map_or(0, |a| a.live);
            (live as f32 / MAX_DATA as f32, lit.contains(id))
        });
        let arriving = arriving
            .unwrap_or_default()
            .iter()
            .map(|fill| (*fill, true));
        let assets: Vec<(f32, bool)> = here.chain(arriving).collect();

        let assets_per_cell = assets.len().div_ceil(MAX_CELLS).max(1);
        let mut cells: Vec<Cell> = assets
            .chunks(assets_per_cell)
            .map(|group| Cell {
                fill: group.iter().map(|(fill, _)| fill).sum::<f32>() / group.len() as f32,
                used: true,
                lit: group.iter().any(|(_, lit)| *lit),
            })
            .collect();
        let free = Cell {
            fill: 0.0,
            used: false,
            lit: false,
        };
        if cells.len() < MIN_CELLS {
            cells.resize(MIN_CELLS, free);
        }
        Map {
            cells,
            assets_per_cell,
        }
    }
}

fn in_order(index: &Index) -> Vec<ObjectId> {
    let mut files: Vec<_> = index
        .entries()
        .filter_map(|(path, entry)| match entry {
            Entry::Folder => None,
            Entry::File(file) => Some((file.added, path, entry)),
            Entry::Partial(partial) => Some((partial.added, path, entry)),
        })
        .collect();
    files.sort_by_key(|(added, path, _)| (*added, *path));
    let used = files.iter().flat_map(|(_, _, entry)| entry.extents());
    let all = used
        .map(|e| e.asset)
        .chain(index.assets().map(|(id, _)| id));
    let mut seen = HashMap::new();
    let mut order = Vec::new();
    for id in all {
        seen.entry(id).or_insert_with(|| order.push(id));
    }
    order
}

#[cfg(test)]
mod tests {
    use vault_core::index::{Change, Extent, File};

    use super::*;

    /// Files of 100 bytes, each in an asset of its own.
    fn index(paths: &[&str]) -> Arc<Index> {
        let mut index = Index::default();
        for (n, path) in paths.iter().enumerate() {
            let id = ObjectId::parse(&format!("{:032x}", 1000 - n)).unwrap();
            index.apply(&Change::AddAsset { id, len: 4096 }).unwrap();
            let entry = Entry::File(File {
                size: 100,
                modified: 0,
                added: n as i64,
                extents: vec![Extent {
                    asset: id,
                    offset: 0,
                    len: 100,
                }],
            });
            let path = (*path).to_owned();
            index.apply(&Change::Put { path, entry }).unwrap();
        }
        Arc::new(index)
    }

    fn names(browser: &Browser) -> Vec<&str> {
        browser.rows().iter().map(Row::name).collect()
    }

    #[test]
    fn folders_come_first_and_add_up() {
        let mut browser = Browser::default();
        browser.set_index(index(&[
            "b.txt",
            "Trip/2/y.jpg",
            "Trip/x.jpg",
            "a.txt",
            "Trip 2/z",
        ]));
        assert_eq!(names(&browser), ["Trip", "Trip 2", "a.txt", "b.txt"]);
        let trip = &browser.rows()[0];
        assert_eq!(
            (trip.folder, trip.size, trip.files, trip.added),
            (true, 200, 2, 2)
        );

        browser.open("Trip");
        assert_eq!(names(&browser), ["2", "x.jpg"]);
        browser.open("Trip/2");
        browser.up();
        assert_eq!(browser.folder(), "Trip");
        assert_eq!(browser.chosen_paths(), ["Trip/2"]);

        // The folder disappears while it is open.
        browser.set_index(index(&["a.txt"]));
        assert_eq!(browser.folder(), "");
        assert_eq!(names(&browser), ["a.txt"]);
    }

    #[test]
    fn searching_looks_inside_folders() {
        let mut browser = Browser::default();
        browser.set_index(index(&["Trip/2/trip.jpg", "Trip/x.jpg", "a.txt"]));
        browser.search(" TRIP ");
        let paths: Vec<&str> = browser.rows().iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, ["Trip", "Trip/2/trip.jpg"]);
        assert_eq!(browser.rows()[0].files, 2);
        browser.open("Trip");
        browser.search("a.txt");
        assert!(browser.rows().is_empty());
        browser.search("");
        assert_eq!(names(&browser), ["2", "x.jpg"]);
    }

    #[test]
    fn several_rows_can_be_selected() {
        let mut browser = Browser::default();
        browser.set_index(index(&["a", "b", "c", "d/a", "d/e"]));
        browser.select(1);
        browser.extend(3);
        assert_eq!(browser.chosen_paths(), ["a", "b", "c"]);
        browser.extend(0);
        assert_eq!(browser.chosen_paths(), ["d", "a"]);
        browser.toggle(3);
        browser.toggle(0);
        assert_eq!(browser.chosen_paths(), ["a", "c"]);
        // It follows the entries when the list changes.
        browser.set_index(index(&["0", "a", "b", "c"]));
        assert_eq!(browser.chosen_paths(), ["a", "c"]);
        browser.select_all();
        assert_eq!(browser.chosen().len(), 4);

        // Something inside a selected folder is not counted twice.
        browser.set_index(index(&["d/a", "d/e"]));
        browser.search("d");
        browser.select_all();
        browser.search("");
        browser.select(0);
        assert_eq!(browser.freed_by_removing(), (8192, 0));
        assert_eq!(browser.folders_in("", &[]), ["d"]);
        assert!(browser.folders_in("", &["d".into()]).is_empty());
    }

    #[test]
    fn the_map_lights_what_is_selected() {
        let mut browser = Browser::default();
        browser.set_index(index(&["a", "t/b", "t/c", "d"]));
        let lit = |map: &Map| -> Vec<usize> {
            let cells = map.cells.iter().enumerate();
            cells.filter(|(_, c)| c.lit).map(|(i, _)| i).collect()
        };
        assert_eq!(lit(&browser.map(None)), [0; 0]);
        browser.reveal(&["t".into()]);
        let map = browser.map(None);
        assert_eq!(
            lit(&map),
            [1, 2],
            "assets are shown in the order they were added"
        );
        assert_eq!((map.cells.len(), map.assets_per_cell), (MIN_CELLS, 1));
        assert_eq!(map.cells.iter().filter(|c| c.used).count(), 4);

        let map = browser.map(Some(&[1.0, 0.25]));
        assert_eq!(lit(&map), [4, 5]);
        assert_eq!(map.cells[5].fill, 0.25);

        let many = browser.map(Some(&[0.5; 1000]));
        assert!(many.cells.len() <= MAX_CELLS);
        assert_eq!(many.assets_per_cell, 7);
    }
}
