use super::{MAX_PREVIEWS, Preview};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::Path;

const VERSION: u8 = 3;
const MAX_FILE_BYTES: u64 = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Grid {
    #[default]
    Auto,
    Dual,
    Quad,
    Focus,
    Nine,
    Custom,
}

impl Grid {
    pub(super) const OPTIONS: [(Self, &'static str); 6] = [
        (Self::Auto, "自动"),
        (Self::Dual, "双画面"),
        (Self::Quad, "四等分"),
        (Self::Focus, "一大多小"),
        (Self::Nine, "九宫格"),
        (Self::Custom, "自定义"),
    ];

    fn dimensions(self, count: usize) -> (u8, u8) {
        match self {
            Self::Auto => match count {
                0 | 1 => (1, 1),
                2 => (2, 1),
                3 | 4 => (2, 2),
                _ => (3, 3),
            },
            Self::Dual => (2, 1),
            Self::Quad => (2, 2),
            Self::Focus | Self::Nine | Self::Custom => (3, 3),
        }
    }

    pub(super) fn fits(self, previews: &[Preview]) -> bool {
        self.cells(previews).is_some()
    }

    pub(super) fn cells(self, previews: &[Preview]) -> Option<Vec<Cell>> {
        let (columns, rows) = self.dimensions(previews.len());
        let spans: Vec<_> = previews
            .iter()
            .enumerate()
            .map(|(index, preview)| match self {
                Self::Focus if index == 0 => Span {
                    columns: 2,
                    rows: 2,
                },
                Self::Custom => preview.span,
                _ => Span::default(),
            })
            .collect();
        if spans.iter().any(|span| !span.is_valid())
            || spans
                .iter()
                .map(|span| u16::from(span.columns) * u16::from(span.rows))
                .sum::<u16>()
                > u16::from(columns) * u16::from(rows)
        {
            return None;
        }

        let mut cells = Vec::with_capacity(previews.len());
        place(&spans, columns, rows, 0, &mut cells).then_some(cells)
    }

    #[cfg(any(windows, test))]
    pub(super) fn tiles(
        self,
        previews: &[Preview],
        width: i32,
        height: i32,
    ) -> impl Iterator<Item = (i32, i32, i32, i32)> {
        let (columns, rows) = self.dimensions(previews.len());
        self.cells(previews)
            .unwrap_or_default()
            .into_iter()
            .map(move |cell| {
                let x = width * i32::from(cell.column) / i32::from(columns);
                let y = height * i32::from(cell.row) / i32::from(rows);
                let right = width * i32::from(cell.column + cell.span.columns) / i32::from(columns);
                let bottom = height * i32::from(cell.row + cell.span.rows) / i32::from(rows);
                (x, y, right - x, bottom - y)
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Span {
    columns: u8,
    rows: u8,
}

impl Span {
    pub(super) const OPTIONS: [(Self, &'static str); 9] = [
        (
            Self {
                columns: 1,
                rows: 1,
            },
            "1×1",
        ),
        (
            Self {
                columns: 2,
                rows: 1,
            },
            "2×1",
        ),
        (
            Self {
                columns: 3,
                rows: 1,
            },
            "3×1",
        ),
        (
            Self {
                columns: 1,
                rows: 2,
            },
            "1×2",
        ),
        (
            Self {
                columns: 2,
                rows: 2,
            },
            "2×2",
        ),
        (
            Self {
                columns: 3,
                rows: 2,
            },
            "3×2",
        ),
        (
            Self {
                columns: 1,
                rows: 3,
            },
            "1×3",
        ),
        (
            Self {
                columns: 2,
                rows: 3,
            },
            "2×3",
        ),
        (
            Self {
                columns: 3,
                rows: 3,
            },
            "3×3",
        ),
    ];

    fn is_valid(self) -> bool {
        (1..=3).contains(&self.columns) && (1..=3).contains(&self.rows)
    }
}

impl Default for Span {
    fn default() -> Self {
        Self {
            columns: 1,
            rows: 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Cell {
    pub(super) column: u8,
    pub(super) row: u8,
    span: Span,
}

fn place(spans: &[Span], columns: u8, rows: u8, occupied: u16, cells: &mut Vec<Cell>) -> bool {
    let Some((&span, remaining)) = spans.split_first() else {
        return true;
    };
    if span.columns > columns || span.rows > rows {
        return false;
    }

    for row in 0..=rows - span.rows {
        for column in 0..=columns - span.columns {
            let mut mask = 0;
            for y in row..row + span.rows {
                for x in column..column + span.columns {
                    mask |= 1u16 << (y * columns + x);
                }
            }
            if occupied & mask == 0 {
                cells.push(Cell { column, row, span });
                if place(remaining, columns, rows, occupied | mask, cells) {
                    return true;
                }
                cells.pop();
            }
        }
    }
    false
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Layout {
    pub(super) grid: Grid,
    pub(super) previews: Vec<Preview>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedLayout {
    version: u8,
    grid: Grid,
    previews: Vec<Preview>,
}

impl SavedLayout {
    fn validate(self) -> Result<Layout, String> {
        let mut rooms = HashSet::new();
        if !(1..=VERSION).contains(&self.version)
            || (self.version == 1 && self.grid != Grid::Auto)
            || !(1..=MAX_PREVIEWS).contains(&self.previews.len())
            || self.previews.iter().any(|preview| {
                preview.room_id == 0
                    || !rooms.insert(preview.room_id)
                    || !preview.span.is_valid()
                    || (self.version == 1 && preview.span != Span::default())
                    || preview.volume > 100
                    || (self.version < 3 && (preview.volume != 100 || !preview.muted))
            })
            || !self.grid.fits(&self.previews)
        {
            return Err("监控室布局版本、房间或占格无效。".to_owned());
        }
        Ok(Layout {
            grid: self.grid,
            previews: self.previews,
        })
    }
}

pub(super) fn save(path: &Path, layout: Layout) -> Result<(), String> {
    let file = SavedLayout {
        version: VERSION,
        grid: layout.grid,
        previews: layout.previews,
    };
    let data = serde_json::to_vec_pretty(&file).map_err(|_| "无法编码监控室布局。".to_owned())?;
    file.validate()?;
    bililiveloom_core::fsutil::write_atomic(path, &data)
        .map_err(|_| "无法写入监控室布局文件。".to_owned())
}

pub(super) fn load(path: &Path) -> Result<Layout, String> {
    let mut data = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_FILE_BYTES + 1).read_to_end(&mut data))
        .map_err(|_| "无法读取监控室布局文件。".to_owned())?;
    decode(&data)
}

fn decode(data: &[u8]) -> Result<Layout, String> {
    if data.len() as u64 > MAX_FILE_BYTES {
        return Err("监控室布局文件过大。".to_owned());
    }
    let layout: SavedLayout =
        serde_json::from_slice(data).map_err(|_| "监控室布局文件格式无效。".to_owned())?;
    layout.validate()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages::live::monitor::PreviewFormat;

    fn preview(room_id: u32, columns: u8, rows: u8) -> Preview {
        Preview {
            room_id,
            format: PreviewFormat::Flv,
            span: Span { columns, rows },
            volume: 100,
            muted: true,
        }
    }

    #[test]
    fn layout_round_trip_preserves_grid_spans_formats_room_order_and_audio() {
        let previews = vec![
            Preview {
                format: PreviewFormat::Hls,
                volume: 35,
                muted: false,
                ..preview(42, 2, 1)
            },
            preview(10, 1, 2),
        ];
        let file = SavedLayout {
            version: VERSION,
            grid: Grid::Custom,
            previews: previews.clone(),
        };
        let json = serde_json::to_vec(&file).unwrap();
        let decoded = decode(&json).unwrap();
        assert_eq!(
            decoded,
            Layout {
                grid: Grid::Custom,
                previews
            }
        );
        assert_eq!(decoded.previews[0].volume, 35);
        assert!(!decoded.previews[0].muted);
        assert!(decoded.previews[1].muted, "default muted state survives");
        let json = String::from_utf8(json).unwrap();
        assert!(json.contains("\"grid\":\"custom\""));
        assert!(json.contains("\"volume\":35"));
        assert!(!json.contains("url"));
    }

    #[test]
    fn reads_existing_layouts_as_single_cells() {
        let json = br#"{"version":1,"grid":"auto","previews":[{"room_id":2,"format":"hls"}]}"#;
        let layout = decode(json).unwrap();
        assert_eq!(layout.grid, Grid::Auto);
        assert_eq!(layout.previews[0].span, Span::default());
        assert_eq!(layout.previews[0].volume, 100);
        assert!(layout.previews[0].muted, "old layouts keep previews muted");
    }

    #[test]
    fn version_two_layouts_load_with_default_audio() {
        let json = br#"{"version":2,"grid":"custom","previews":[{"room_id":2,"format":"hls","span":{"columns":2,"rows":1}},{"room_id":5,"format":"flv"}]}"#;
        let layout = decode(json).unwrap();
        assert_eq!(layout.previews[0].span, Span { columns: 2, rows: 1 });
        assert!(layout.previews.iter().all(|preview| preview.volume == 100 && preview.muted));
    }

    #[test]
    fn rejects_unsupported_versions_invalid_rooms_duplicate_entries_bad_spans_and_audio() {
        for json in [
            r#"{"version":4,"grid":"auto","previews":[{"room_id":2,"format":"hls"}]}"#,
            r#"{"version":1,"grid":"auto","previews":[{"room_id":0,"format":"hls"}]}"#,
            r#"{"version":1,"grid":"auto","previews":[{"room_id":2,"format":"hls"},{"room_id":2,"format":"flv"}]}"#,
            r#"{"version":2,"grid":"custom","previews":[{"room_id":2,"format":"hls","span":{"columns":0,"rows":2}}]}"#,
            r#"{"version":2,"grid":"custom","previews":[{"room_id":2,"format":"hls","span":{"columns":3,"rows":3}},{"room_id":5,"format":"flv"}]}"#,
            r#"{"version":3,"grid":"auto","previews":[{"room_id":2,"format":"hls","volume":101}]}"#,
            r#"{"version":2,"grid":"auto","previews":[{"room_id":2,"format":"hls","volume":40}]}"#,
        ] {
            assert!(decode(json.as_bytes()).is_err(), "{json}");
        }
    }

    #[test]
    fn auto_tiles_fill_expected_grids_and_absorb_odd_pixels() {
        let previews: Vec<_> = (1..=9).map(|id| preview(id, 1, 1)).collect();
        let tiles = |count| Grid::Auto.tiles(&previews[..count], 901, 601);
        assert_eq!(tiles(0).count(), 0);
        assert_eq!(tiles(1).collect::<Vec<_>>(), [(0, 0, 901, 601)]);
        assert_eq!(
            tiles(2).collect::<Vec<_>>(),
            [(0, 0, 450, 601), (450, 0, 451, 601)]
        );
        assert_eq!(tiles(3).nth(2), Some((0, 300, 450, 301)));
        assert_eq!(tiles(4).last(), Some((450, 300, 451, 301)));
        assert_eq!(tiles(5).nth(4), Some((300, 200, 300, 200)));
        assert_eq!(tiles(9).last(), Some((600, 400, 301, 201)));
    }

    #[test]
    fn focus_reserves_top_left_four_cells_and_five_small_slots() {
        let previews: Vec<_> = (1..=7).map(|id| preview(id, 1, 1)).collect();
        assert_eq!(
            Grid::Focus
                .tiles(&previews[..6], 900, 600)
                .collect::<Vec<_>>(),
            [
                (0, 0, 600, 400),
                (600, 0, 300, 200),
                (600, 200, 300, 200),
                (0, 400, 300, 200),
                (300, 400, 300, 200),
                (600, 400, 300, 200),
            ]
        );
        assert!(!Grid::Focus.fits(&previews));
        assert!(!Grid::Dual.fits(&previews));
        assert!(!Grid::Quad.fits(&previews));
        assert!(Grid::Nine.fits(&previews));
    }

    #[test]
    fn custom_layout_rearranges_initial_cells_when_a_later_span_needs_them() {
        let previews = [preview(1, 1, 1), preview(2, 3, 2), preview(3, 1, 2)];
        assert!(!Grid::Custom.fits(&previews));

        let previews = [preview(1, 1, 1), preview(2, 1, 1), preview(3, 2, 3)];
        assert_eq!(
            Grid::Custom.tiles(&previews, 300, 300).collect::<Vec<_>>(),
            [(0, 0, 100, 100), (0, 100, 100, 100), (100, 0, 200, 300)]
        );
        let previews = [preview(1, 2, 1), preview(2, 2, 3), preview(3, 1, 1)];
        assert!(!Grid::Custom.fits(&previews));
    }
}
