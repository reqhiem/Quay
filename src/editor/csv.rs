use gpui_kit::component::table::{Column, TableDelegate, TableState};
use gpui_kit::*;

/// RFC 4180 records: quoted fields may hold commas, newlines and doubled quotes.
pub(super) fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let (mut rows, mut row, mut field) = (Vec::new(), Vec::new(), String::new());
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (quoted, c) {
            (true, '"') if chars.peek() == Some(&'"') => {
                field.push('"');
                chars.next();
            }
            (true, '"') => quoted = false,
            (true, c) => field.push(c),
            (false, '"') if field.is_empty() => quoted = true,
            (false, ',') => row.push(std::mem::take(&mut field)),
            (false, '\n') => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            (false, '\r') => {}
            (false, c) => field.push(c),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

/// The first record is the header; rows may be ragged.
pub(super) struct Csv {
    header: Vec<SharedString>,
    rows: Vec<Vec<SharedString>>,
    columns: usize,
}

impl Csv {
    pub(super) fn new(text: &str) -> Self {
        let mut records = parse_csv(text)
            .into_iter()
            .map(|r| r.into_iter().map(SharedString::from).collect::<Vec<_>>());
        let header = records.next().unwrap_or_default();
        let rows: Vec<_> = records.collect();
        let columns = rows.iter().map(Vec::len).fold(header.len(), usize::max);
        Self {
            header,
            rows,
            columns,
        }
    }
}

impl TableDelegate for Csv {
    fn columns_count(&self, _: &App) -> usize {
        self.columns
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, ix: usize, _: &App) -> Column {
        // Keyed by index: header names may repeat or be empty.
        Column::new(
            ix.to_string(),
            self.header.get(ix).cloned().unwrap_or_default(),
        )
    }

    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        self.rows[row].get(col).cloned().unwrap_or_default()
    }
}
