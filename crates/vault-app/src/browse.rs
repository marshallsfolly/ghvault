//! Which part of the vault is on screen: a folder or a search, the selection,
//! and the map of assets.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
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
    /// For a folder, of everything inside it.
    pub size: u64,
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

fn parent(path: &str) -> &str {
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
    selected: Option<usize>,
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

    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    pub fn selection(&self) -> Option<&Row> {
        self.rows.get(self.selected?)
    }

    pub fn select(&mut self, row: usize) {
        self.selected = (row < self.rows.len()).then_some(row);
    }

    /// Goes to the folder an entry is in, and selects it.
    pub fn reveal(&mut self, path: &str) {
        self.query.clear();
        self.folder = parent(path).to_owned();
        self.selected = None;
        self.list();
        self.selected = self.rows.iter().position(|r| r.path == path);
    }

    pub fn open(&mut self, folder: &str) {
        self.folder = folder.to_owned();
        self.query.clear();
        self.selected = None;
        self.list();
    }

    /// Goes up a folder, leaving the one we came from selected.
    pub fn up(&mut self) {
        let from = self.folder.clone();
        if !from.is_empty() {
            self.reveal(&from);
        }
    }

    /// Looks for a name anywhere below the current folder.
    pub fn search(&mut self, query: &str) {
        self.query = query.trim().to_owned();
        self.selected = None;
        self.list();
    }

    fn is_folder(&self, path: &str) -> bool {
        !matches!(self.index.get(path), Some(Entry::File(_))) && self.index.is_used(path)
    }

    fn list(&mut self) {
        let selected = self.selection().map(|r| r.path.clone());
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
                        files: 0,
                        added: i64::MIN,
                    });
                    if let Entry::File(file) = entry {
                        row.folder = end < path.len();
                        row.size += file.size;
                        row.files += 1;
                        row.added = row.added.max(file.added);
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
        self.selected = selected.and_then(|path| self.rows.iter().position(|r| r.path == path));
    }

    /// The assets that hold a file, or everything in a folder.
    pub fn assets_of(&self, path: &str) -> HashSet<ObjectId> {
        let own = self.index.get(path);
        let entries = self.index.under(path).map(|(_, entry)| entry);
        let files = own.into_iter().chain(entries).filter_map(|e| match e {
            Entry::File(file) => Some(file),
            Entry::Folder => None,
        });
        files.flat_map(|f| &f.extents).map(|e| e.asset).collect()
    }

    /// Bytes stored on GitHub, including space left by removed files.
    pub fn stored(&self) -> u64 {
        self.index.assets().map(|(_, asset)| asset.len).sum()
    }

    /// The map, with the selection lit. While uploading, `arriving` holds how
    /// much of each new asset is done, and those are lit instead.
    pub fn map(&self, arriving: Option<&[f32]>) -> Map {
        let lit = match (arriving, self.selection()) {
            (None, Some(row)) => self.assets_of(&row.path),
            _ => HashSet::new(),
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
            Entry::File(file) => Some((file.added, path, file)),
            Entry::Folder => None,
        })
        .collect();
    files.sort_by_key(|(added, path, _)| (*added, *path));
    let used = files.iter().flat_map(|(_, _, f)| &f.extents);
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
        assert_eq!(browser.selection().unwrap().path, "Trip/2");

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
    fn the_map_lights_what_is_selected() {
        let mut browser = Browser::default();
        browser.set_index(index(&["a", "t/b", "t/c", "d"]));
        let lit = |map: &Map| -> Vec<usize> {
            let cells = map.cells.iter().enumerate();
            cells.filter(|(_, c)| c.lit).map(|(i, _)| i).collect()
        };
        assert_eq!(lit(&browser.map(None)), [0; 0]);
        browser.reveal("t");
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
