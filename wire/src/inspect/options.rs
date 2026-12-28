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
/// Positional windows apply to every table at the given start. For nested
/// tables sharing a start, use `ContainingByte` to page each level by its
/// own containing row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TableSelection {
    /// Materialize `window` for the table whose first entry begins on the boundary of `table_start_byte`.
    WindowAt {
        table_start_byte: usize,
        window: TableWindow,
    },
    /// Materialize an exact bit-addressed table. Its indices can start
    /// above zero when the table is one partition of a larger sequence.
    WindowAtBit {
        table_start: super::BitPos,
        window: TableWindow,
    },
    /// Materialize the `page_size`-aligned page containing `byte_offset` in whichever table owns it.
    ContainingByte {
        byte_offset: usize,
        page_size: usize,
    },
    /// Begin at the first row that touches this byte and continue forward
    /// for at most `page_size` rows. For densely packed fields multiple
    /// rows in the byte may straddle an aligned page boundary.
    FromByte {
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
    pub const fn window_at_bit(table_start: super::BitPos, window: TableWindow) -> Self {
        Self::WindowAtBit {
            table_start,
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

    #[inline]
    pub const fn from_byte(byte_offset: usize, page_size: usize) -> Self {
        Self::FromByte {
            byte_offset,
            page_size,
        }
    }
}

/// A byte or bit-addressed table in this input, or a group relative
/// to its arithmetic partition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectFocus {
    Byte(usize),
    Group {
        scope: super::ScopeSpec,
        index: u32,
    },
    TableRow {
        table_start: super::BitPos,
        index: u32,
    },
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
    /// Share the same window precedence across byte, packed and bit tables.
    /// The range uses the indices displayed in the syntax tree.
    pub(super) fn table_window(
        &self,
        start: super::BitPos,
        limit: usize,
        entries: std::ops::Range<usize>,
        mut locate: impl FnMut(usize) -> Option<usize>,
    ) -> Option<TableWindow> {
        let clip = |window: TableWindow| {
            let window = window.clamped(entries.end);
            TableWindow::new(
                window.start.max(entries.start),
                window.end.max(entries.start),
            )
        };
        for &selection in &self.table_selections {
            match selection {
                TableSelection::WindowAt {
                    table_start_byte,
                    window,
                } if start.bit == 0 && table_start_byte == start.byte as usize => {
                    return Some(clip(window));
                }
                TableSelection::WindowAtBit {
                    table_start,
                    window,
                } if table_start == start => return Some(clip(window)),
                _ => {}
            }
        }
        for &selection in &self.table_selections {
            let (byte_offset, page_size) = match selection {
                TableSelection::ContainingByte {
                    byte_offset,
                    page_size,
                }
                | TableSelection::FromByte {
                    byte_offset,
                    page_size,
                } => (byte_offset, page_size),
                _ => continue,
            };
            if start.byte as usize <= byte_offset
                && byte_offset < limit
                && let Some(hit) = locate(byte_offset)
            {
                let page = page_size.max(1);
                let first = if matches!(selection, TableSelection::FromByte { .. }) {
                    hit
                } else {
                    hit / page * page
                };
                return Some(clip(TableWindow::new(first, first.saturating_add(page))));
            }
        }
        (entries.len() > self.table_inline_limit)
            .then(|| TableWindow::new(entries.start, entries.start + self.table_inline_limit))
    }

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

    /// Select a forward page so even rows packed across the final byte
    /// of an aligned page remain visible. For a nested table, open its
    /// enclosing rows by physical position and its own page by row index.
    pub fn with_table_page(self, focus: InspectFocus, page_size: usize) -> Self {
        let (options, byte) = match focus {
            InspectFocus::Byte(byte) => (self, byte),
            InspectFocus::TableRow { table_start, index } => {
                let first = index as usize;
                let window = TableWindow::new(first, first.saturating_add(page_size.max(1)));
                (
                    self.with_table_selection(TableSelection::window_at_bit(table_start, window)),
                    table_start.byte as usize,
                )
            }
            InspectFocus::Group { .. } => return self,
        };
        options.with_table_selection(TableSelection::from_byte(byte, page_size))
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
