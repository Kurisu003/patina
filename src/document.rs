//! Document model: layers, selection and snapshot history.
//!
//! Every history entry is a full `DocState`, but because surfaces and masks
//! are copy-on-write tile tables, a snapshot only owns the tiles that changed
//! since the previous one.

use crate::blend::BlendMode;
use crate::selection::Selection;
use crate::surface::Surface;
use std::path::PathBuf;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Undo history limit (Edit > Preferences): by step count or by memory.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum HistoryLimit {
    Steps(usize),
    /// Bytes of pixel and selection data the history may hold.
    Memory(u64),
}

static LIMIT_BY_MEMORY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static LIMIT_STEPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(200);
static LIMIT_BYTES: AtomicU64 = AtomicU64::new(8 << 30);
/// Memory mode still stops at this many steps (keeps the accounting cheap).
const MEMORY_MODE_MAX_STEPS: usize = 2000;

pub fn set_history_limit(l: HistoryLimit) {
    match l {
        HistoryLimit::Steps(n) => {
            LIMIT_STEPS.store(n.max(1), Ordering::Relaxed);
            LIMIT_BY_MEMORY.store(false, Ordering::Relaxed);
        }
        HistoryLimit::Memory(b) => {
            LIMIT_BYTES.store(b, Ordering::Relaxed);
            LIMIT_BY_MEMORY.store(true, Ordering::Relaxed);
        }
    }
}

fn history_limit() -> HistoryLimit {
    if LIMIT_BY_MEMORY.load(Ordering::Relaxed) { HistoryLimit::Memory(LIMIT_BYTES.load(Ordering::Relaxed)) } else { HistoryLimit::Steps(LIMIT_STEPS.load(Ordering::Relaxed)) }
}

/// Adds the tiles of `st` not seen yet to `seen`, returns their bytes.
/// Tile tables shared with an already counted state are skipped whole.
fn add_unique_bytes(st: &DocState, tables: &mut HashSet<usize>, tiles: &mut HashSet<usize>) -> u64 {
    let mut bytes = 0u64;
    for l in &st.layers {
        if tables.insert(Arc::as_ptr(&l.surface.tiles) as usize) {
            for t in l.surface.tiles.iter().flatten() {
                if tiles.insert(Arc::as_ptr(t) as usize) {
                    bytes += crate::surface::TILE_BYTES as u64;
                }
            }
        }
    }
    if let Some(m) = &st.selection.mask {
        if tables.insert(Arc::as_ptr(&m.tiles) as *const u8 as usize) {
            for t in m.tiles.iter() {
                if let crate::selection::MTile::Partial(p) = t {
                    if tiles.insert(Arc::as_ptr(p) as *const u8 as usize) {
                        bytes += crate::surface::TILE_PX as u64;
                    }
                }
            }
        }
    }
    bytes
}
pub fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone)]
pub struct Layer {
    pub id: u64,
    pub name: String,
    pub hidden: bool,
    pub opacity: f32,
    pub blend: BlendMode,
    pub surface: Surface,
    /// Editable text this layer was rendered from (Text tool in Editable
    /// mode). Only valid while the surface is untouched since rendering.
    pub text: Option<Arc<TextObject>>,
}

/// The words, font and colors of an editable text layer.
#[derive(Clone)]
pub struct TextObject {
    pub text: String,
    pub params: crate::text::TextParams,
    pub origin: [f32; 2],
    pub primary: [u8; 4],
    pub secondary: [u8; 4],
    /// Tile table of the surface right after rendering; any other edit to
    /// the layer replaces it, which turns the text into plain pixels.
    pub rendered: std::sync::Weak<Vec<crate::surface::TileRef>>,
}

impl Layer {
    pub fn new(name: impl Into<String>, surface: Surface) -> Self {
        Layer { id: next_id(), name: name.into(), hidden: false, opacity: 1.0, blend: BlendMode::Normal, surface, text: None }
    }

    /// The editable text of this layer, if it has not been painted over.
    pub fn editable_text(&self) -> Option<&TextObject> {
        self.text.as_deref().filter(|t| std::ptr::eq(t.rendered.as_ptr(), Arc::as_ptr(&self.surface.tiles)))
    }
}

#[derive(Clone)]
pub struct DocState {
    pub width: u32,
    pub height: u32,
    /// Bottom to top.
    pub layers: Vec<Layer>,
    pub current: usize,
    pub selection: Selection,
}

impl DocState {
    pub fn layer(&self) -> &Layer {
        &self.layers[self.current]
    }
    pub fn layer_mut(&mut self) -> &mut Layer {
        &mut self.layers[self.current]
    }
}

pub struct HistoryItem {
    pub label: String,
    pub state: DocState,
}

pub struct View {
    /// Screen pixels per image pixel.
    pub zoom: f32,
    /// Image coordinate shown at the viewport centre.
    pub center: [f32; 2],
    /// Set when the view should be fitted to the window next frame.
    pub fit_pending: bool,
}

pub struct Document {
    pub state: DocState,
    pub history: Vec<HistoryItem>,
    pub history_pos: usize,
    /// History position that matches the file on disk.
    pub clean_pos: Option<usize>,
    pub path: Option<PathBuf>,
    pub title: String,
    pub view: View,
    pub id: u64,
}

impl Document {
    pub fn new(title: impl Into<String>, width: u32, height: u32, background: Option<[u8; 4]>) -> Self {
        let surface = match background {
            Some(c) => Surface::filled(width, height, crate::surface::premul(c)),
            None => Surface::new(width, height),
        };
        let layer = Layer::new("Background", surface);
        Self::from_layers(title, width, height, vec![layer], "New Image")
    }

    pub fn from_layers(title: impl Into<String>, width: u32, height: u32, layers: Vec<Layer>, label: &str) -> Self {
        let current = layers.len() - 1;
        let state = DocState { width, height, layers, current, selection: Selection::default() };
        Document {
            history: vec![HistoryItem { label: label.into(), state: state.clone() }],
            state,
            history_pos: 0,
            clean_pos: Some(0),
            path: None,
            title: title.into(),
            view: View { zoom: 1.0, center: [width as f32 / 2.0, height as f32 / 2.0], fit_pending: true },
            id: next_id(),
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.clean_pos != Some(self.history_pos)
    }

    pub fn mark_clean(&mut self) {
        self.clean_pos = Some(self.history_pos);
    }

    /// Record the current state as a new history step.
    pub fn commit(&mut self, label: impl Into<String>) {
        self.history.truncate(self.history_pos + 1);
        if let Some(c) = self.clean_pos {
            if c > self.history_pos {
                self.clean_pos = None;
            }
        }
        self.history.push(HistoryItem { label: label.into(), state: self.state.clone() });
        self.history_pos += 1;
        self.enforce_history_limit();
    }

    /// Drop the oldest undo steps until the history fits the limit set in
    /// the preferences. Never drops the current step or redo steps.
    pub fn enforce_history_limit(&mut self) {
        self.enforce_limit(history_limit());
    }

    fn enforce_limit(&mut self, limit: HistoryLimit) {
        let drop = match limit {
            HistoryLimit::Steps(max) => self.history.len().saturating_sub(max.max(1)),
            HistoryLimit::Memory(budget) => {
                // walk newest to oldest; the first step that no longer fits
                // and everything older goes
                let mut tables = HashSet::new();
                let mut tiles = HashSet::new();
                let mut total = 0u64;
                let mut keep_from = 0;
                for i in (0..self.history.len()).rev() {
                    total += add_unique_bytes(&self.history[i].state, &mut tables, &mut tiles);
                    if (total > budget && i < self.history_pos) || self.history.len() - i > MEMORY_MODE_MAX_STEPS {
                        keep_from = i + 1;
                        break;
                    }
                }
                keep_from
            }
        };
        let drop = drop.min(self.history_pos);
        if drop > 0 {
            self.history.drain(0..drop);
            self.history_pos -= drop;
            self.clean_pos = self.clean_pos.and_then(|c| c.checked_sub(drop));
        }
    }

    /// Memory held by this document's undo history (pixels + selections).
    pub fn history_bytes(&self) -> u64 {
        let mut tables = HashSet::new();
        let mut tiles = HashSet::new();
        self.history.iter().map(|h| add_unique_bytes(&h.state, &mut tables, &mut tiles)).sum()
    }

    /// Discard uncommitted changes (e.g. a cancelled tool preview).
    pub fn revert_uncommitted(&mut self) {
        self.state = self.history[self.history_pos].state.clone();
    }

    pub fn can_undo(&self) -> bool {
        self.history_pos > 0
    }
    pub fn can_redo(&self) -> bool {
        self.history_pos + 1 < self.history.len()
    }
    pub fn undo(&mut self) {
        if self.can_undo() {
            self.history_pos -= 1;
            self.state = self.history[self.history_pos].state.clone();
        }
    }
    pub fn redo(&mut self) {
        if self.can_redo() {
            self.history_pos += 1;
            self.state = self.history[self.history_pos].state.clone();
        }
    }
    pub fn goto_history(&mut self, pos: usize) {
        if pos < self.history.len() {
            self.history_pos = pos;
            self.state = self.history[pos].state.clone();
        }
    }

    pub fn display_name(&self) -> String {
        if self.is_dirty() { format!("{}*", self.title) } else { self.title.clone() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surface::{IRect, TILE_BYTES};

    fn paint_step(d: &mut Document, n: u8, limit: HistoryLimit) {
        // touch every tile so each step owns a full layer of new tiles
        let b = d.state.layers[0].surface.bounds();
        d.state.layers[0].surface.par_tiles_mut(b, true, |t, _| t.set(0, 0, [n, n, n, 255]));
        d.commit(format!("step {n}"));
        d.enforce_limit(limit);
    }

    #[test]
    fn history_limits() {
        // 512 x 512 = 4 tiles per full layer
        let layer = 4 * TILE_BYTES as u64;
        let mut d = Document::new("t", 512, 512, Some([255, 255, 255, 255]));
        for n in 0..10 {
            paint_step(&mut d, n, HistoryLimit::Steps(5));
        }
        assert_eq!(d.history.len(), 5);
        // memory: room for 3 full layers of tiles
        let mem = HistoryLimit::Memory(3 * layer);
        paint_step(&mut d, 20, mem);
        assert_eq!(d.history.len(), 3, "{} bytes", d.history_bytes());
        assert!(d.history_bytes() <= 3 * layer);
        // undo then commit: redo steps are cut, still within budget
        d.undo();
        paint_step(&mut d, 21, mem);
        assert!(d.history_bytes() <= 3 * layer);
        // the current step is never dropped, even over budget
        paint_step(&mut d, 22, HistoryLimit::Memory(1));
        assert_eq!(d.history.len(), 1);
        assert_eq!(d.history_pos, 0);
        // a step that changes one tile costs one tile
        let before = d.history_bytes();
        d.state.layers[0].surface.par_tiles_mut(IRect::new(0, 0, 10, 10), true, |t, _| t.set(1, 1, [0, 0, 0, 255]));
        d.commit("small");
        assert_eq!(d.history_bytes() - before, TILE_BYTES as u64);
    }
}
