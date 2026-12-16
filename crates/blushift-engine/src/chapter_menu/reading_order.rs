//! 无编号 OCR 菜单的格子拆分和阅读顺序。

use super::ocr::{
    CandidateSource, ChapterNameCandidate, OcrLine, OcrWord, is_generic_chapter_label, is_ui_text,
    join_words, looks_like_name, normalize_name, split_label_and_title,
};

#[derive(Clone, Copy)]
struct Bounds {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

impl Bounds {
    fn new(left: f64, top: f64, width: f64, height: f64) -> Option<Self> {
        let right = left + width;
        let bottom = top + height;
        (left.is_finite()
            && top.is_finite()
            && right.is_finite()
            && bottom.is_finite()
            && right > left
            && bottom > top)
            .then_some(Self {
                left,
                top,
                right,
                bottom,
            })
    }

    fn of_candidate(candidate: &ChapterNameCandidate) -> Option<Self> {
        Self::new(candidate.x, candidate.y, candidate.width, candidate.height)
    }

    fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }

    fn width(self) -> f64 {
        self.right - self.left
    }

    fn height(self) -> f64 {
        self.bottom - self.top
    }

    fn center_y(self) -> f64 {
        self.top + self.height() / 2.0
    }

    fn same_position(self, other: Self) -> bool {
        let overlap_x = self.right.min(other.right) - self.left.max(other.left);
        let overlap_y = self.bottom.min(other.bottom) - self.top.max(other.top);
        overlap_x >= 0.75 * self.width().max(other.width())
            && overlap_y >= 0.75 * self.height().max(other.height())
    }

    fn column_alignment(self, anchor: Self, tolerance: f64) -> Option<(u8, f64)> {
        let left_gap = self.left - anchor.left;
        if left_gap.abs() <= tolerance {
            return Some((0, left_gap.abs()));
        }

        // 起点对齐优先。居中和靠右的列允许字框宽度变化。
        let right_gap = self.right - anchor.right;
        let center_gap = left_gap / 2.0 + right_gap / 2.0;
        let gap = center_gap.abs().min(right_gap.abs());
        let overlap = self.right.min(anchor.right) - self.left.max(anchor.left);
        (gap <= tolerance && overlap >= 0.5 * self.width().min(anchor.width())).then_some((1, gap))
    }
}

fn median_height(mut heights: Vec<f64>) -> f64 {
    let middle = (heights.len() - 1) / 2;
    *heights.select_nth_unstable_by(middle, f64::total_cmp).1
}

fn split_line(line: &OcrLine) -> Vec<(String, Option<Bounds>)> {
    let words: Vec<_> = line
        .words
        .iter()
        .filter(|word| !word.text.trim().is_empty())
        .collect();
    let raw = line.text.trim();
    let words_text = || join_words(words.iter().map(|word| word.text.as_str()));
    let located: Vec<_> = words
        .iter()
        .filter_map(|&word| {
            Bounds::new(word.x, word.y, word.width, word.height).map(|bounds| (word, bounds))
        })
        .collect();

    if located.len() < 2 || located.len() != words.len() {
        let text = if raw.is_empty() {
            words_text()
        } else {
            raw.to_owned()
        };
        let bounds = located
            .into_iter()
            .map(|(_, bounds)| bounds)
            .reduce(Bounds::union);
        return vec![(text, bounds)];
    }

    let mut distinct: Vec<(&OcrWord, Bounds)> = Vec::with_capacity(located.len());
    for (word, bounds) in located {
        if !distinct.iter().any(|(previous, position)| {
            word.text.trim() == previous.text.trim() && bounds.same_position(*position)
        }) {
            distinct.push((word, bounds));
        }
    }
    distinct.sort_by(|(_, left), (_, right)| left.left.total_cmp(&right.left));

    // 以字框高度估算词距，允许普通标题的词间留白。
    let gap = (1.5 * median_height(distinct.iter().map(|(_, bounds)| bounds.height()).collect()))
        .max(20.0);
    let cell_text = |start, end| {
        join_words(
            distinct[start..end]
                .iter()
                .map(|(word, _)| word.text.as_str()),
        )
    };
    let mut cells = Vec::new();
    let mut start = 0;
    let mut cell = distinct[0].1;
    for (end, &(_, bounds)) in distinct.iter().enumerate().skip(1) {
        if bounds.left - cell.right > gap {
            cells.push((cell_text(start, end), Some(cell)));
            start = end;
            cell = bounds;
        } else {
            cell = cell.union(bounds);
        }
    }

    // Paddle 的整行文本可能直接拼入重叠的重复区域。
    let text = if start == 0
        && !raw.is_empty()
        && (distinct.len() == words.len() || raw != words_text())
    {
        raw.to_owned()
    } else {
        cell_text(start, distinct.len())
    };
    cells.push((text, Some(cell)));
    cells
}

/// 提取全部无编号候选，按行自上而下、从左到右返回。
pub(super) fn unnumbered(lines: &[OcrLine]) -> Vec<ChapterNameCandidate> {
    let mut candidates: Vec<ChapterNameCandidate> = Vec::new();
    for line in lines {
        for (text, bounds) in split_line(line) {
            let name = normalize_name(&text);
            if !looks_like_name(&name)
                || is_ui_text(&name)
                || is_generic_chapter_label(&name)
                || split_label_and_title(&name, false).is_some()
            {
                continue;
            }
            if bounds.is_some_and(|bounds| {
                candidates.iter().any(|candidate| {
                    candidate.name == name
                        && Bounds::of_candidate(candidate)
                            .is_some_and(|previous| bounds.same_position(previous))
                })
            }) {
                continue;
            }
            let (x, y, width, height) = bounds.map_or((0.0, 0.0, 0.0, 0.0), |bounds| {
                (bounds.left, bounds.top, bounds.width(), bounds.height())
            });
            let raw = line.text.trim();
            candidates.push(ChapterNameCandidate {
                name,
                source: CandidateSource::OcrLine,
                label: None,
                line_text: Some(if raw.is_empty() { text } else { raw.to_owned() }),
                x,
                y,
                width,
                height,
                padded: false,
            });
        }
    }

    let order = indices(&candidates, "row-ltr");
    let mut candidates: Vec<_> = candidates.into_iter().map(Some).collect();
    order
        .into_iter()
        .map(|index| candidates[index].take().unwrap())
        .collect()
}

type Positioned = (usize, Bounds);

/// 返回阅读顺序对应的原数组索引。无坐标项保留原索引位置。
pub(super) fn indices(candidates: &[ChapterNameCandidate], order: &str) -> Vec<usize> {
    let mut result: Vec<_> = (0..candidates.len()).collect();
    let located: Vec<_> = candidates
        .iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            Bounds::of_candidate(candidate).map(|bounds| (index, bounds))
        })
        .collect();
    if located.len() < 2 {
        return result;
    }

    let height = median_height(located.iter().map(|(_, bounds)| bounds.height()).collect());
    let row_tolerance = (height * 0.45).max(8.0);
    let mut by_y = located.clone();
    by_y.sort_by(|(_, left), (_, right)| left.center_y().total_cmp(&right.center_y()));

    // 每行使用其首个字框的中心作为固定锚点，避免相邻项逐个把分组拉长。
    let mut rows: Vec<Vec<Positioned>> = Vec::new();
    for entry in by_y {
        if let Some(row) = rows.last_mut()
            && entry.1.center_y() - row[0].1.center_y() <= row_tolerance
        {
            row.push(entry);
        } else {
            rows.push(vec![entry]);
        }
    }

    for row in &mut rows {
        row.sort_by(|(a, left), (b, right)| {
            let direction = if order == "row-rtl" {
                right.left.total_cmp(&left.left)
            } else {
                left.left.total_cmp(&right.left)
            };
            direction.then(a.cmp(b))
        });
    }
    let ordered = if matches!(order, "column-ltr" | "column-rtl") {
        column_indices(rows, height.max(12.0), order == "column-rtl")
    } else {
        rows.into_iter().flatten().map(|(index, _)| index).collect()
    };
    for ((slot, _), index) in located.into_iter().zip(ordered) {
        result[slot] = index;
    }
    result
}

fn column_indices(rows: Vec<Vec<Positioned>>, tolerance: f64, rtl: bool) -> Vec<usize> {
    struct Column {
        anchor: Bounds,
        last_row: usize,
        indices: Vec<usize>,
    }

    let mut columns: Vec<Column> = Vec::new();
    for (row, entries) in rows.into_iter().enumerate() {
        for (index, bounds) in entries {
            let column = columns
                .iter_mut()
                .filter(|column| column.last_row != row)
                .filter_map(|column| {
                    bounds
                        .column_alignment(column.anchor, tolerance)
                        .map(|score| (score, column))
                })
                .min_by(|(a, _), (b, _)| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
            if let Some((_, column)) = column {
                column.last_row = row;
                column.indices.push(index);
            } else {
                columns.push(Column {
                    anchor: bounds,
                    last_row: row,
                    indices: vec![index],
                });
            }
        }
    }

    columns.sort_by(|left, right| {
        if rtl {
            right.anchor.left.total_cmp(&left.anchor.left)
        } else {
            left.anchor.left.total_cmp(&right.anchor.left)
        }
    });
    columns
        .into_iter()
        .flat_map(|column| column.indices)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(text: &str, x: f64, y: f64, width: f64) -> OcrWord {
        OcrWord {
            text: text.into(),
            x,
            y,
            width,
            height: 20.0,
        }
    }

    fn line(text: &str, words: Vec<OcrWord>) -> OcrLine {
        OcrLine {
            text: text.into(),
            words,
        }
    }

    fn title(text: &str, x: f64, y: f64, width: f64) -> OcrLine {
        line(text, vec![word(text, x, y, width)])
    }

    fn names(candidates: &[ChapterNameCandidate]) -> Vec<&str> {
        candidates
            .iter()
            .map(|candidate| candidate.name.as_str())
            .collect()
    }

    #[test]
    fn reads_jittered_two_by_three_grid_in_all_four_orders() {
        let candidates = unnumbered(&[
            title("Sixth", 505.0, 98.0, 57.0),
            title("Second", 240.0, 20.0, 71.0),
            title("Fourth", 15.0, 101.0, 65.0),
            title("First", 18.0, 26.0, 42.0),
            title("Third", 501.0, 23.0, 50.0),
            title("Fifth", 244.0, 105.0, 49.0),
        ]);
        assert_eq!(
            names(&candidates),
            ["First", "Second", "Third", "Fourth", "Fifth", "Sixth"]
        );
        assert_eq!(indices(&candidates, "row-ltr"), [0, 1, 2, 3, 4, 5]);
        assert_eq!(indices(&candidates, "row-rtl"), [2, 1, 0, 5, 4, 3]);
        assert_eq!(indices(&candidates, "column-ltr"), [0, 3, 1, 4, 2, 5]);
        assert_eq!(indices(&candidates, "column-rtl"), [2, 5, 1, 4, 0, 3]);
    }

    #[test]
    fn splits_shuffled_words_into_cells_and_filters_each_cell() {
        let candidates = unnumbered(&[line(
            "Play Me River Crossing Back 07. Opening Chapter 9 12",
            vec![
                word("Chapter 9", 780.0, 30.0, 80.0),
                word("Play", 0.0, 30.0, 36.0),
                word("Crossing", 250.0, 30.0, 60.0),
                word("12", 920.0, 30.0, 18.0),
                word("Me", 42.0, 32.0, 23.0),
                word("Back", 460.0, 30.0, 38.0),
                word("River", 201.0, 31.0, 43.0),
                word("07. Opening", 600.0, 30.0, 95.0),
            ],
        )]);
        assert_eq!(names(&candidates), ["Play Me", "River Crossing"]);
        let first = &candidates[0];
        assert_eq!(
            (first.x, first.y, first.width, first.height),
            (0.0, 30.0, 65.0, 22.0)
        );
        assert_eq!(first.source, CandidateSource::OcrLine);
        assert_eq!(first.label, None);
        assert!(!first.padded);
    }

    #[test]
    fn keeps_single_cell_text_and_joins_words_when_it_is_missing() {
        let candidates = unnumbered(&[
            line("The Long Goodbye", vec![word("The", 12.0, 8.0, 31.0)]),
            line(
                "  ",
                vec![
                    word("Road", 78.0, 60.0, 45.0),
                    word("Open", 25.0, 61.0, 47.0),
                ],
            ),
            line("Special Features", vec![word("Special", 12.0, 120.0, 51.0)]),
        ]);
        assert_eq!(names(&candidates), ["The Long Goodbye", "Open Road"]);
        assert_eq!(candidates[1].line_text.as_deref(), Some("Open Road"));
    }

    #[test]
    fn deduplicates_overlapping_recognition_and_keeps_repeated_titles() {
        let candidates = unnumbered(&[
            line(
                "Echo Echo",
                vec![
                    word("Echo", 20.0, 10.0, 43.0),
                    word("Echo", 21.0, 11.0, 43.0),
                ],
            ),
            title("Echo", 22.0, 11.0, 42.0),
            title("Echo", 240.0, 12.0, 46.0),
            title("Echo", 20.0, 70.0, 43.0),
        ]);
        assert_eq!(names(&candidates), ["Echo", "Echo", "Echo"]);
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.x)
                .collect::<Vec<_>>(),
            [20.0, 240.0, 20.0]
        );
    }

    #[test]
    fn groups_different_title_widths_and_incomplete_rows_by_column() {
        let candidates = unnumbered(&[
            title("Very Long First Title", 18.0, 12.0, 205.0),
            title("Right", 275.0, 14.0, 45.0),
            title("Very Long Second Title", 272.0, 71.0, 220.0),
            title("Short", 22.0, 130.0, 49.0),
        ]);
        assert_eq!(indices(&candidates, "column-ltr"), [0, 3, 1, 2]);
        assert_eq!(indices(&candidates, "column-rtl"), [1, 2, 0, 3]);
        assert_eq!(indices(&candidates, "row-rtl"), [1, 0, 2, 3]);
    }

    #[test]
    fn groups_centered_titles_with_different_widths() {
        let candidates = unnumbered(&[
            title("First Long Title", 30.0, 12.0, 140.0),
            title("Right", 277.0, 14.0, 45.0),
            title("Left", 81.0, 72.0, 38.0),
            title("Second Long Title", 220.0, 70.0, 160.0),
        ]);
        assert_eq!(indices(&candidates, "column-ltr"), [0, 2, 1, 3]);
        assert_eq!(indices(&candidates, "column-rtl"), [1, 3, 0, 2]);
    }

    #[test]
    fn row_groups_do_not_chain_nearby_y_positions() {
        let candidates = unnumbered(&[
            title("Lower", 0.0, 32.0, 50.0),
            title("Middle", 120.0, 26.0, 60.0),
            title("Upper", 240.0, 20.0, 50.0),
        ]);
        assert_eq!(names(&candidates), ["Middle", "Upper", "Lower"]);
        assert_eq!(indices(&candidates, "row-rtl"), [1, 0, 2]);
    }

    #[test]
    fn preserves_unlocated_titles_and_their_slots() {
        let candidates = unnumbered(&[
            title("Right", 230.0, 30.0, 46.0),
            line("Echo", vec![]),
            title("Left", 0.0, 30.0, 44.0),
            line("Echo", vec![word("Echo", f64::NAN, 0.0, 44.0)]),
        ]);
        assert_eq!(names(&candidates), ["Left", "Echo", "Right", "Echo"]);
        assert_eq!(indices(&candidates, "row-rtl"), [2, 1, 0, 3]);
        assert_eq!(indices(&candidates, "column-rtl"), [2, 1, 0, 3]);

        let candidates = unnumbered(&[line("Zebra", vec![]), line("Alpha", vec![])]);
        assert_eq!(names(&candidates), ["Zebra", "Alpha"]);
        assert_eq!(indices(&candidates, "column-rtl"), [0, 1]);
        assert!(indices(&[], "row-ltr").is_empty());
    }
}
