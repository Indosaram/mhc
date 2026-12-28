//! `read_file` for spreadsheets: agy's sheet and cell windows over LibreOffice's flat XML.

use std::path::Path;

use maho_ai::utils::abort::AbortSignal;
use maho_ext_api::ContentBlock;
use quick_xml::{Reader, events::Event};
use serde::Deserialize;

use crate::media::{Resolution, Scratch, office, pages, shown, to_pdf};

const DEFAULT_CELLS: usize = 2_000;
const MAX_CELLS: usize = 20_000;
/// Pages drawn for the `visual` layer at most.
const VISUAL_PAGES: usize = 20;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SpreadsheetOptions {
    sheet_index: Option<usize>,
    visible_cells: Option<String>,
    media_resolution: Option<Resolution>,
    content_layers: Option<Vec<String>>,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Cell {
    value: String,
    formula: Option<String>,
}

#[derive(Debug, Default)]
struct Sheet {
    name: String,
    /// The filled cells by (row, column), both from 0.
    cells: std::collections::BTreeMap<(usize, usize), Cell>,
}

/// An inclusive block of cells, rows and columns from 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area {
    top: usize,
    left: usize,
    bottom: usize,
    right: usize,
}

fn column_name(mut column: usize) -> String {
    let mut name = Vec::new();
    loop {
        name.push(b'A' + (column % 26) as u8);
        if column < 26 {
            break;
        }
        column = column / 26 - 1;
    }
    name.iter().rev().map(|b| char::from(*b)).collect()
}

fn parse_cell(text: &str) -> Option<(usize, usize)> {
    let text = text.replace('$', "").to_ascii_uppercase();
    let split = text.find(|c: char| c.is_ascii_digit())?;
    let (letters, digits) = text.split_at(split);
    if letters.is_empty() || letters.len() > 3 || !letters.bytes().all(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let column = letters
        .bytes()
        .fold(0, |sum, b| sum * 26 + usize::from(b - b'A') + 1);
    let row: usize = digits.parse().ok()?;
    Some((row.checked_sub(1)?, column - 1))
}

impl Area {
    fn parse(text: &str) -> Result<Self, String> {
        let (from, to) = text.split_once(':').unwrap_or((text, text));
        let cell = |part: &str| {
            parse_cell(part).ok_or_else(|| {
                format!(
                    "model output error: invalid tool call error (invalid_args) SpreadsheetOptions.VisibleCells {text:?} is not a cell range like \"A1:D10\": parsing cell range {text:?}: {:?} is not a cell reference like A1",
                    part.to_ascii_uppercase()
                )
            })
        };
        let ((top, left), (bottom, right)) = (cell(from)?, cell(to)?);
        Ok(Self {
            top: top.min(bottom),
            left: left.min(right),
            bottom: top.max(bottom),
            right: left.max(right),
        })
    }

    fn width(self) -> usize {
        self.right - self.left + 1
    }

    fn len(self) -> usize {
        (self.bottom - self.top + 1) * self.width()
    }

    /// The part inside `other`; `None` when they do not meet.
    fn within(self, other: Self) -> Option<Self> {
        let area = Self {
            top: self.top.max(other.top),
            left: self.left.max(other.left),
            bottom: self.bottom.min(other.bottom),
            right: self.right.min(other.right),
        };
        (area.top <= area.bottom && area.left <= area.right).then_some(area)
    }

    /// Whole rows from the top holding at most `cells` cells.
    fn first(self, cells: usize) -> Self {
        let rows = (cells / self.width()).max(1);
        Self {
            bottom: self.bottom.min(self.top + rows - 1),
            ..self
        }
    }
}

impl std::fmt::Display for Area {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", column_name(self.left), self.top + 1)?;
        if self.len() > 1 {
            write!(f, ":{}{}", column_name(self.right), self.bottom + 1)?;
        }
        Ok(())
    }
}

impl Sheet {
    fn used(&self) -> Option<Area> {
        let rows = self.cells.keys().map(|(row, _)| *row);
        let columns = self.cells.keys().map(|(_, column)| *column);
        Some(Area {
            top: rows.clone().min()?,
            left: columns.clone().min()?,
            bottom: rows.max()?,
            right: columns.max()?,
        })
    }

    fn table(&self, area: Area, formulas: bool) -> String {
        let mut text: String = (area.left..=area.right)
            .map(|column| format!("\t{}", column_name(column)))
            .collect();
        for row in area.top..=area.bottom {
            text.push_str(&format!("\n{}", row + 1));
            for column in area.left..=area.right {
                text.push('\t');
                let Some(cell) = self.cells.get(&(row, column)) else {
                    continue;
                };
                text.push_str(&cell.value.replace(['\t', '\n'], " "));
                if let Some(formula) = cell.formula.as_deref().filter(|_| formulas) {
                    text.push_str(&format!(" [{formula}]"));
                }
            }
        }
        text
    }
}

/// The sheets of a flat OpenDocument spreadsheet.
fn parse(xml: &str) -> Result<Vec<Sheet>, String> {
    let failed = |error: &dyn std::fmt::Display| format!("the spreadsheet is unreadable: {error}");
    let mut reader = Reader::from_str(xml);
    let mut sheets: Vec<Sheet> = Vec::new();
    let (mut row, mut row_repeat, mut column) = (0, 1, 0);
    // The cell being read, how often it repeats, and whether its text is being read.
    let mut open: Option<(Cell, usize)> = None;
    let (mut paragraph, mut note) = (false, false);
    loop {
        let event = reader.read_event().map_err(|error| failed(&error))?;
        let empty = matches!(event, Event::Empty(_));
        match event {
            Event::Eof => break,
            Event::Start(tag) | Event::Empty(tag) => {
                let attribute = |name: &str| {
                    tag.attributes()
                        .filter_map(Result::ok)
                        .find(|attribute| attribute.key.as_ref() == name)
                        .and_then(|attribute| {
                            quick_xml::escape::unescape(&attribute.value)
                                .ok()
                                .map(std::borrow::Cow::into_owned)
                        })
                };
                let count = |name: &str| {
                    attribute(name)
                        .and_then(|count| count.parse::<usize>().ok())
                        .unwrap_or(1)
                };
                match tag.name().as_ref() {
                    "table:table" => {
                        sheets.push(Sheet {
                            name: attribute("table:name").unwrap_or_default(),
                            ..Sheet::default()
                        });
                        row = 0;
                    }
                    "table:table-row" => {
                        row_repeat = count("table:number-rows-repeated");
                        column = 0;
                        if empty {
                            row += row_repeat;
                        }
                    }
                    "table:table-cell" | "table:covered-table-cell" => {
                        let repeat = count("table:number-columns-repeated");
                        if empty {
                            column += repeat;
                        } else {
                            let cell = Cell {
                                value: String::new(),
                                formula: attribute("table:formula").map(|formula| {
                                    formula
                                        .trim_start_matches("of:")
                                        .replace("[.", "")
                                        .replace(":.", ":")
                                        .replace(']', "")
                                }),
                            };
                            open = Some((cell, repeat));
                        }
                    }
                    "office:annotation" => note = !empty,
                    "text:p" if !empty && !note => {
                        if let Some((cell, _)) = &mut open {
                            paragraph = true;
                            if !cell.value.is_empty() {
                                cell.value.push('\n');
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::Text(text) if paragraph => {
                if let Some((cell, _)) = &mut open {
                    cell.value.push_str(&text.xml10_content());
                }
            }
            Event::GeneralRef(entity) if paragraph => {
                if let Some((cell, _)) = &mut open {
                    let text = quick_xml::escape::unescape(&format!("&{};", &*entity))
                        .map_err(|error| failed(&error))?
                        .into_owned();
                    cell.value.push_str(&text);
                }
            }
            Event::End(tag) => match tag.name().as_ref() {
                "office:annotation" => note = false,
                "text:p" => paragraph = false,
                "table:table-cell" | "table:covered-table-cell" => {
                    if let (Some((cell, repeat)), Some(sheet)) = (open.take(), sheets.last_mut()) {
                        if !cell.value.is_empty() || cell.formula.is_some() {
                            for r in row..row + row_repeat {
                                for c in column..column + repeat {
                                    sheet.cells.insert((r, c), cell.clone());
                                }
                            }
                        }
                        column += repeat;
                    }
                }
                "table:table-row" => row += row_repeat,
                _ => {}
            },
            _ => {}
        }
    }
    Ok(sheets)
}

/// What a read shows: its first line, the options it names, and the cells of each sheet.
#[derive(Debug, PartialEq)]
struct View {
    header: String,
    details: Vec<String>,
    areas: Vec<(usize, Area)>,
}

fn view(sheets: &[Sheet], options: &SpreadsheetOptions) -> Result<View, String> {
    let range = options
        .visible_cells
        .as_deref()
        .map(Area::parse)
        .transpose()?;
    let used: Vec<Option<Area>> = sheets.iter().map(Sheet::used).collect();
    let title = |index: usize| format!("{} {:?}", index + 1, sheets[index].name);
    let titles = |separator: &str, close: &str| {
        (0..sheets.len())
            .map(|index| {
                let area = used[index].map_or_else(|| "empty".to_owned(), |area| area.to_string());
                format!("{}{separator}{area}{close}", title(index))
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let total: usize = used.iter().flatten().map(|area| area.len()).sum();
    if options.sheet_index.is_none() && range.is_none() && total <= DEFAULT_CELLS {
        return Ok(View {
            header: format!(
                "Showing all {} sheets: {}.",
                sheets.len(),
                titles(" (", ")")
            ),
            details: Vec::new(),
            areas: used
                .iter()
                .enumerate()
                .filter_map(|(index, area)| Some((index, (*area)?)))
                .collect(),
        });
    }
    let wanted = options.sheet_index.unwrap_or(1);
    let index = wanted
        .checked_sub(1)
        .filter(|index| *index < sheets.len())
        .ok_or_else(|| {
            let names: Vec<String> = (0..sheets.len()).map(title).collect();
            format!(
                "model output error: invalid tool call error (invalid_args) SpreadsheetOptions.SheetIndex {wanted} is out of range: workbook has {} sheet{} ({})",
                sheets.len(),
                if sheets.len() == 1 { "" } else { "s" },
                names.join(", ")
            )
        })?;
    let mut details = vec![format!("SheetIndex={wanted}")];
    let sheet = title(index);
    let Some(whole) = used[index] else {
        return Ok(View {
            header: format!("Showing sheet {sheet} (empty)."),
            details,
            areas: Vec::new(),
        });
    };
    let (header, area) = match range {
        Some(range) => {
            let area = range
                .within(whole)
                .ok_or_else(|| {
                    format!(
                        "SpreadsheetOptions.VisibleCells {range} is outside the used range {whole} of sheet {sheet}"
                    )
                })?
                .first(MAX_CELLS);
            details.push(format!("VisibleCells={area}"));
            let header = if area == whole {
                format!("Showing sheet {sheet} ({whole}).")
            } else {
                format!("Showing sheet {sheet} {area} of {whole}.")
            };
            (header, area)
        }
        None => {
            let area = whole.first(DEFAULT_CELLS);
            let of = if area == whole {
                String::new()
            } else {
                format!(" of {whole}")
            };
            let header = if options.sheet_index.is_none() {
                format!(
                    "Showing sheet {sheet} {area}{of} (default window; workbook has {} sheet{}: {}). Set SheetIndex and/or VisibleCells to view other sheets or cells.",
                    sheets.len(),
                    if sheets.len() == 1 { "" } else { "s" },
                    titles(" ", "")
                )
            } else if area == whole {
                format!("Showing sheet {sheet} ({whole}).")
            } else {
                format!(
                    "Showing sheet {sheet} {area}{of} (default window). Set VisibleCells to view other cells."
                )
            };
            (header, area)
        }
    };
    Ok(View {
        header,
        details,
        areas: vec![(index, area)],
    })
}

pub async fn read(
    path: &Path,
    mime: &str,
    options: SpreadsheetOptions,
    signal: Option<&AbortSignal>,
) -> Result<Vec<ContentBlock>, String> {
    let scratch = Scratch::new()?;
    let flat = office(path, "fods", &scratch, signal).await?;
    let xml = tokio::fs::read_to_string(&flat)
        .await
        .map_err(|error| format!("failed to read file: {error}"))?;
    let sheets = parse(&xml)?;
    let View {
        header,
        mut details,
        areas,
    } = view(&sheets, &options)?;
    let resolution = options.media_resolution.unwrap_or(Resolution::Medium);
    let layers = options
        .content_layers
        .filter(|layers| !layers.is_empty())
        .unwrap_or_else(|| vec!["data".into()]);
    let has = |name: &str| layers.iter().any(|layer| layer == name);
    details.extend([
        format!("MediaResolution={}", resolution.name()),
        format!("ContentLayers=[{}]", layers.join(",")),
    ]);
    let mut content = vec![ContentBlock::text(format!(
        "{header}\n{}",
        shown(mime, &details)
    ))];
    if has("data") || has("formulas") {
        for (index, area) in &areas {
            let sheet = &sheets[*index];
            content.push(ContentBlock::text(format!(
                "Sheet {} {:?}\n{}",
                index + 1,
                sheet.name,
                sheet.table(*area, has("formulas"))
            )));
        }
    }
    if has("visual") {
        // LibreOffice prints the whole workbook, so the drawing is not narrowed to the cells.
        let pdf = to_pdf(path, &scratch, signal).await?;
        content.extend(pages(&pdf, (1, VISUAL_PAGES), resolution, &scratch, signal).await?);
    }
    Ok(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn book(big: bool) -> Vec<Sheet> {
        let mut xml = String::from(
            r#"<d><table:table table:name="Sales"><table:table-row><table:table-cell><text:p>Item &amp; name</text:p></table:table-cell><table:table-cell><text:p>Qty</text:p></table:table-cell></table:table-row><table:table-row><table:table-cell><text:p>Pen</text:p></table:table-cell><table:table-cell><text:p>3</text:p></table:table-cell><table:table-cell table:formula="of:=[.B2]*2"><text:p>6</text:p></table:table-cell></table:table-row></table:table><table:table table:name="Two"><table:table-row><table:table-cell/><table:table-cell><text:p>1.5</text:p></table:table-cell></table:table-row></table:table>"#,
        );
        if big {
            xml.push_str(r#"<table:table table:name="Big"><table:table-row table:number-rows-repeated="900"><table:table-cell table:number-columns-repeated="3"><text:p>7</text:p></table:table-cell></table:table-row></table:table>"#);
        }
        xml.push_str("</d>");
        parse(&xml).expect("sheets")
    }

    fn header(
        big: bool,
        sheet_index: Option<usize>,
        cells: Option<&str>,
    ) -> Result<String, String> {
        view(
            &book(big),
            &SpreadsheetOptions {
                sheet_index,
                visible_cells: cells.map(str::to_owned),
                ..SpreadsheetOptions::default()
            },
        )
        .map(|view| view.header)
    }

    #[test]
    fn headers_match_what_agy_printed_for_the_same_workbooks() {
        for (big, index, cells, expected) in [
            (
                false,
                None,
                None,
                r#"Showing all 2 sheets: 1 "Sales" (A1:C2), 2 "Two" (B1)."#,
            ),
            (false, Some(1), None, r#"Showing sheet 1 "Sales" (A1:C2)."#),
            (
                false,
                None,
                Some("A1:B2"),
                r#"Showing sheet 1 "Sales" A1:B2 of A1:C2."#,
            ),
            (
                true,
                None,
                None,
                r#"Showing sheet 1 "Sales" A1:C2 (default window; workbook has 3 sheets: 1 "Sales" A1:C2, 2 "Two" B1, 3 "Big" A1:C900). Set SheetIndex and/or VisibleCells to view other sheets or cells."#,
            ),
            (
                true,
                Some(3),
                Some("A890:C905"),
                r#"Showing sheet 3 "Big" A890:C900 of A1:C900."#,
            ),
        ] {
            assert_eq!(header(big, index, cells).as_deref(), Ok(expected));
        }
        assert_eq!(
            header(false, Some(9), None),
            Err(r#"model output error: invalid tool call error (invalid_args) SpreadsheetOptions.SheetIndex 9 is out of range: workbook has 2 sheets (1 "Sales", 2 "Two")"#.into())
        );
        assert_eq!(
            header(false, None, Some("zz")),
            Err(r#"model output error: invalid tool call error (invalid_args) SpreadsheetOptions.VisibleCells "zz" is not a cell range like "A1:D10": parsing cell range "zz": "ZZ" is not a cell reference like A1"#.into())
        );
    }

    #[test]
    fn cells_keep_their_place_and_formulas() {
        let sheets = book(false);
        let area = sheets[0].used().expect("used");
        assert_eq!(
            sheets[0].table(area, true),
            "\tA\tB\tC\n1\tItem & name\tQty\t\n2\tPen\t3\t6 [=B2*2]"
        );
    }

    #[test]
    fn columns_count_past_z() {
        for (column, name) in [(0, "A"), (25, "Z"), (26, "AA"), (701, "ZZ"), (702, "AAA")] {
            assert_eq!(column_name(column), name);
            assert_eq!(parse_cell(&format!("{name}1")), Some((0, column)));
        }
    }
}
