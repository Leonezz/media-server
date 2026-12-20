//! Options controlling bounded syntax tree materialization.

/// Default number of entries materialized inline before omitting remaining table entries.
pub const DEFAULT_TABLE_INLINE_LIMIT: usize = 64;

/// Half-open entry index window `[start, end)` to materialize during traced table inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TableWindow {
    pub start: usize,
    pub end: usize,
}

impl TableWindow {
    #[inline]
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    #[inline]
    pub fn clamped(self, count: usize) -> Self {
        let start = self.start.min(count);
        let end = self.end.min(count).max(start);
        Self { start, end }
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.start >= self.end
    }

    #[inline]
    pub const fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }
}

/// Targeted window selection for a repeated table inside an inspected buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TableSelection {
    /// Materialize `window` for the table whose first entry begins at `table_start_byte`.
    WindowAt {
        table_start_byte: usize,
        window: TableWindow,
    },
    /// Materialize the `page_size`-aligned page containing `byte_offset` in whichever table owns it.
    ContainingByte {
        byte_offset: usize,
        page_size: usize,
    },
}

impl TableSelection {
    #[inline]
    pub const fn window_at(byte_offset: usize, window: TableWindow) -> Self {
        Self::WindowAt {
            table_start_byte: byte_offset,
            window,
        }
    }

    #[inline]
    pub const fn containing_byte(byte_offset: usize, page_size: usize) -> Self {
        Self::ContainingByte {
            byte_offset,
            page_size,
        }
    }
}

/// A physical byte in this input or a repeated group whose position can
/// differ between records. A group is relative to its arithmetic partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectFocus {
    Byte(usize),
    Group { scope: super::ScopeSpec, index: u32 },
}

impl From<usize> for InspectFocus {
    fn from(byte: usize) -> Self {
        Self::Byte(byte)
    }
}

/// Configuration passed to traced inspection entry points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectOptions {
    pub table_inline_limit: usize,
    pub table_selections: Vec<TableSelection>,
    /// Location to prioritize when tracing arithmetic partitions.
    pub arithmetic_focus: Option<InspectFocus>,
    /// Target node count per arithmetic partition when browsing interactively.
    /// Finish the current top-level group, then summarize subsequent symbols.
    pub arithmetic_page_size: Option<usize>,
}

impl Default for InspectOptions {
    fn default() -> Self {
        Self {
            table_inline_limit: DEFAULT_TABLE_INLINE_LIMIT,
            table_selections: Vec::new(),
            arithmetic_focus: None,
            arithmetic_page_size: None,
        }
    }
}

impl InspectOptions {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep a window covering this byte by folding already decoded symbols
    /// into counted ranges. Offsets are relative to the original input.
    pub fn with_arithmetic_focus(mut self, byte: usize) -> Self {
        self.arithmetic_focus = Some(InspectFocus::Byte(byte));
        self
    }

    /// Keep a bounded window around a byte or group and expose the surrounding
    /// ranges for further expansion. This never changes symbol consumption.
    pub fn with_arithmetic_page(mut self, focus: impl Into<InspectFocus>, nodes: usize) -> Self {
        self.arithmetic_focus = Some(focus.into());
        self.arithmetic_page_size = Some(nodes.max(1));
        self
    }

    #[inline]
    pub fn with_table_inline_limit(mut self, limit: usize) -> Self {
        self.table_inline_limit = limit;
        self
    }

    #[inline]
    pub fn with_table_selection(mut self, selection: TableSelection) -> Self {
        self.table_selections.push(selection);
        self
    }

    #[inline]
    pub fn with_table_selections(
        mut self,
        selections: impl IntoIterator<Item = TableSelection>,
    ) -> Self {
        self.table_selections.extend(selections);
        self
    }
}
