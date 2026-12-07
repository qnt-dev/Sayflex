use rust_ocr_engine::{
    ReconstructedElement, reconstruct_text, reconstruct_visual_paragraphs, reconstruct_visual_rows,
};
use rust_protocol::{OcrFailureKind, OcrLine, PhysicalPoint, PhysicalQuad, PhysicalRect};

fn line(text: &str, x: i32, y: i32, width: u32, confidence_milli: u16) -> OcrLine {
    OcrLine {
        quad: None,
        text: text.to_owned(),
        bounds: PhysicalRect {
            x,
            y,
            width,
            height: 18,
        },
        confidence_milli,
        ocr_readings_disagree: false,
    }
}

fn two_columns_shuffled() -> Vec<OcrLine> {
    vec![
        line("Right two", 240, 42, 90, 940),
        line("Left one", 20, 10, 80, 930),
        line("Right one", 240, 10, 90, 920),
        line("Left two", 20, 42, 80, 910),
    ]
}

fn hyphenated(first: &str, second: &str) -> Vec<OcrLine> {
    vec![line(first, 10, 10, 80, 950), line(second, 10, 30, 80, 950)]
}

fn element(
    text: &str,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    confidence_milli: u16,
) -> ReconstructedElement {
    ReconstructedElement {
        quad: None,
        text: text.to_owned(),
        bounds: PhysicalRect {
            x,
            y,
            width,
            height,
        },
        confidence_milli,
        ocr_readings_disagree: false,
    }
}

#[test]
fn same_baseline_fragments_form_one_visual_row_with_both_masks() {
    let damage_type = element("DAMAGE TYPE:I", 30, 180, 112, 21, 990);
    let magical = element("Magical", 135, 185, 51, 14, 980);

    let rows = reconstruct_visual_rows(&[damage_type.clone(), magical.clone()]);

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "DAMAGE TYPE:I Magical");
    assert_eq!(rows[0].fragments, vec![damage_type.bounds, magical.bounds]);
    assert_eq!(
        rows[0].bounds,
        PhysicalRect {
            x: 30,
            y: 180,
            width: 156,
            height: 21,
        }
    );
}

#[test]
fn distant_icon_counters_never_merge_into_one_visual_row() {
    let forty_five = element("45", 54, 366, 24, 18, 995);
    let two_seventy_five = element("275", 610, 366, 38, 18, 995);

    let rows = reconstruct_visual_rows(&[forty_five.clone(), two_seventy_five.clone()]);

    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].fragments, vec![forty_five.bounds]);
    assert_eq!(rows[1].fragments, vec![two_seventy_five.bounds]);
}

#[test]
fn titles_of_neighbouring_cards_stay_separate_rows() {
    // Two news cards side by side (dota2.com): 51 px between their titles at
    // a 41 px text height.
    let second_card = element("The International Main Event", 1251, 938, 349, 41, 980);
    let third_card = element("Secret Shop, and More", 1651, 940, 272, 41, 980);

    let rows = reconstruct_visual_rows(&[second_card.clone(), third_card.clone()]);

    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].text, "The International Main Event");
    assert_eq!(rows[1].text, "Secret Shop, and More");
}

#[test]
fn a_caption_and_the_link_beside_it_stay_separate_rows() {
    // dota2.com at 2560 px detection: 15 px between the boxes at 21 px.
    let caption = element("LATEST NEWS", 834, 693, 136, 21, 990);
    let link = element("VIEW ALL", 985, 693, 93, 21, 976);

    let rows = reconstruct_visual_rows(&[caption, link]);

    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].text, "LATEST NEWS");
    assert_eq!(rows[1].text, "VIEW ALL");
}

#[test]
fn read_more_label_does_not_join_the_ocr_rows_of_a_review() {
    let body = element("I copied the file to my computer", 15, 140, 311, 20, 997);
    let label = element("Читать ещё", 329, 140, 74, 20, 995);
    let rows = reconstruct_visual_rows(&[body, label]);
    let blocks = reconstruct_visual_paragraphs(&rows);

    assert_eq!(rows.len(), 2);
    assert_eq!(blocks[0].text, "I copied the file to my computer");
    assert_eq!(blocks[1].text, "Читать ещё");
    assert_eq!(blocks[0].bounds.width, 311);
}

#[test]
fn a_word_split_by_the_detector_still_joins_its_row() {
    let first = element("Lightning Bolt", 40, 100, 120, 20, 980);
    let second = element("base cooldown", 172, 101, 118, 20, 980);

    let rows = reconstruct_visual_rows(&[first, second]);

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "Lightning Bolt base cooldown");
}

#[test]
fn overlapping_bounds_of_slanted_lines_do_not_form_one_visual_row() {
    // An inclined long line has a tall axis-aligned box. These two boxes
    // overlap heavily even though their actual text baselines are distinct.
    // Old captures have only these rectangles, so the fallback must be safe.
    let first = element("First complete line", 140, 170, 1240, 280, 980);
    let second = element("Second complete line", 130, 215, 1240, 285, 980);

    let rows = reconstruct_visual_rows(&[first, second]);

    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].text, "First complete line");
    assert_eq!(rows[1].text, "Second complete line");
}

fn tilted_element(text: &str, x: f64, y: f64, width: f64, degrees: f64) -> ReconstructedElement {
    let angle = degrees.to_radians();
    let (sin, cos) = angle.sin_cos();
    let points = [(x, y), (x + width, y), (x + width, y + 20.0), (x, y + 20.0)].map(|(x, y)| {
        PhysicalPoint {
            x: (200.0 + x * cos - y * sin).round() as i32,
            y: (200.0 + x * sin + y * cos).round() as i32,
        }
    });
    let left = points.iter().map(|point| point.x).min().unwrap();
    let top = points.iter().map(|point| point.y).min().unwrap();
    let right = points.iter().map(|point| point.x).max().unwrap();
    let bottom = points.iter().map(|point| point.y).max().unwrap();
    let mut result = element(
        text,
        left,
        top,
        (right - left) as u32,
        (bottom - top) as u32,
        980,
    );
    result.quad = Some(PhysicalQuad { points });
    result
}

#[test]
fn positive_and_negative_slopes_keep_distinct_baselines_and_exact_quads() {
    for degrees in [-18.0, 12.0] {
        let first = tilted_element("First line", 0.0, 0.0, 600.0, degrees);
        let second = tilted_element("Second line", 0.0, 32.0, 600.0, degrees);
        let rows = reconstruct_visual_rows(&[first.clone(), second.clone()]);
        assert_eq!(rows.len(), 2, "slope {degrees}");
        assert_eq!(rows[0].quad, first.quad);
        assert_eq!(rows[1].quad, second.quad);
        assert_eq!(rows[0].fragment_quads, vec![first.quad.unwrap()]);
    }
}

#[test]
fn a_game_caption_below_the_icon_stays_separate_from_a_percent_stat() {
    let rows = [
        (
            element("+ 15% Debuff Duration", 85, 17, 202, 28, 980),
            [(86, 17), (287, 18), (287, 45), (85, 44)],
        ),
        (
            element("+ 10% Spell Amplification", 86, 39, 226, 29, 992),
            [(86, 39), (312, 40), (312, 68), (86, 66)],
        ),
        (
            element("Timeless", 21, 52, 65, 22, 1000),
            [(21, 52), (86, 53), (85, 74), (21, 73)],
        ),
    ]
    .map(|(mut row, points)| {
        row.quad = Some(PhysicalQuad {
            points: points.map(|(x, y)| PhysicalPoint { x, y }),
        });
        row
    });
    let blocks = reconstruct_visual_paragraphs(&reconstruct_visual_rows(&rows));

    assert_eq!(blocks.len(), 3);
    for (block, row) in blocks.iter().zip(&rows) {
        assert_eq!(block.text, row.text);
        assert_eq!(block.fragments, [row.bounds]);
        assert_eq!(block.quad, row.quad);
    }
}

#[test]
fn tilted_word_fragments_merge_in_local_baseline_coordinates() {
    let first = tilted_element("A complete", 0.0, 0.0, 110.0, 15.0);
    let second = tilted_element("phrase", 118.0, 0.0, 70.0, 15.0);
    let rows = reconstruct_visual_rows(&[first.clone(), second.clone()]);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "A complete phrase");
    assert_eq!(
        rows[0].fragment_quads,
        vec![first.quad.unwrap(), second.quad.unwrap()]
    );
    assert!(rows[0].quad.unwrap().is_within(rows[0].bounds));
    assert_eq!(rows[0].fragments, vec![first.bounds, second.bounds]);
}

#[test]
fn arabic_row_reads_from_the_right_without_reversing_recognized_words() {
    let left = tilted_element("اليومية", 0.0, 0.0, 58.0, 12.0);
    let right = tilted_element("مهامك", 63.0, 0.0, 43.0, 12.0);
    let rows = reconstruct_visual_rows(&[left.clone(), right.clone()]);

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "مهامك اليومية");
    assert_eq!(rows[0].fragments, [right.bounds, left.bounds]);
    assert_eq!(
        rows[0].fragment_quads,
        [right.quad.unwrap(), left.quad.unwrap()]
    );

    let lines = [left, right].map(|part| OcrLine {
        text: part.text,
        quad: part.quad,
        bounds: part.bounds,
        confidence_milli: part.confidence_milli,
        ocr_readings_disagree: part.ocr_readings_disagree,
    });
    assert_eq!(reconstruct_text(&lines, 650).unwrap().text, "مهامك اليومية");
}

#[test]
fn a_latin_title_and_year_keep_their_order_inside_an_arabic_row() {
    let elements = [
        tilted_element("جاهز", 0.0, 0.0, 38.0, 0.0),
        tilted_element("Open", 41.0, 0.0, 36.0, 0.0),
        tilted_element("File", 80.0, 0.0, 30.0, 0.0),
        tilted_element("2026", 113.0, 0.0, 36.0, 0.0),
        tilted_element("التقرير", 152.0, 0.0, 55.0, 0.0),
    ];
    let rows = reconstruct_visual_rows(&elements);
    let order = [4, 1, 2, 3, 0];

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "التقرير Open File 2026 جاهز");
    assert_eq!(rows[0].fragments, order.map(|i| elements[i].bounds));
    assert_eq!(
        rows[0].fragment_quads,
        order.map(|i| elements[i].quad.unwrap())
    );
}

#[test]
fn english_row_uses_physical_reading_order_when_ocr_returns_the_right_box_first() {
    let left = element("Open", 10, 20, 40, 18, 980);
    let right = element("File 2026", 54, 19, 84, 18, 980);
    let rows = reconstruct_visual_rows(&[right.clone(), left.clone()]);

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "Open File 2026");
    assert_eq!(rows[0].fragments, [left.bounds, right.bounds]);
    assert!(rows[0].fragment_quads.is_empty());
}

#[test]
fn perspective_quad_survives_reconstruction_without_becoming_a_rectangle() {
    let quad = PhysicalQuad {
        points: [
            PhysicalPoint { x: 10, y: 10 },
            PhysicalPoint { x: 410, y: 70 },
            PhysicalPoint { x: 405, y: 96 },
            PhysicalPoint { x: 7, y: 35 },
        ],
    };
    let source = OcrLine {
        text: "A perspective line".to_owned(),
        bounds: PhysicalRect {
            x: 7,
            y: 10,
            width: 403,
            height: 86,
        },
        quad: Some(quad),
        confidence_milli: 980,
        ocr_readings_disagree: true,
    };
    let reconstructed = reconstruct_text(&[source], 650).unwrap();
    let rows = reconstruct_visual_rows(&reconstructed.elements);
    assert_eq!(rows[0].quad, Some(quad));
    assert_eq!(rows[0].fragment_quads, vec![quad]);
    assert_eq!(rows[0].confidence_milli, 980);
    assert!(rows[0].ocr_readings_disagree);
}

#[test]
fn invalid_quad_uses_legacy_bounds_without_panicking() {
    let mut source = element("A line", 0, 0, 100, 20, 980);
    source.quad = Some(PhysicalQuad {
        points: [PhysicalPoint { x: 0, y: 0 }; 4],
    });
    let rows = reconstruct_visual_rows(&[source]);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].quad, None);
    assert!(rows[0].fragment_quads.is_empty());
}

#[test]
fn tilted_reading_order_uses_baselines_instead_of_box_tops() {
    // The longer second line's AABB starts above the shorter first line.
    let first = tilted_element("First short line", 0.0, 0.0, 120.0, -18.0);
    let second = tilted_element("Second longer line", 0.0, 32.0, 600.0, -18.0);
    let lines = [second, first].map(|element| OcrLine {
        text: element.text,
        bounds: element.bounds,
        quad: element.quad,
        confidence_milli: element.confidence_milli,
        ocr_readings_disagree: element.ocr_readings_disagree,
    });
    let reconstructed = reconstruct_text(&lines, 650).unwrap();
    assert_eq!(reconstructed.elements[0].text, "First short line");
    assert_eq!(reconstructed.elements[1].text, "Second longer line");
}

#[test]
fn document_paragraphs_keep_date_short_signature_and_line_masks_separate() {
    let mut elements = [
        ("Recipient", 0.0, 0.0, 140.0),
        ("April 12,2030", 800.0, 40.0, 220.0),
        ("First paragraph begins", 0.0, 100.0, 1000.0),
        ("A sentence ends here.", 0.0, 132.0, 1000.0),
        ("The next sentence continues", 0.0, 164.0, 1000.0),
        ("and finishes.", 0.0, 196.0, 180.0),
        ("Second paragraph begins", 0.0, 260.0, 1000.0),
        ("and continues", 0.0, 292.0, 1000.0),
        ("before finishing.", 0.0, 324.0, 180.0),
        ("Thank you.", 0.0, 356.0, 180.0),
        ("Sincerely,", 0.0, 420.0, 130.0),
        ("A. Example", 0.0, 452.0, 150.0),
    ]
    .map(|(text, x, y, width)| tilted_element(text, x, y, width, 11.0));
    elements[4].ocr_readings_disagree = true;
    let rows = reconstruct_visual_rows(&elements);
    assert_eq!(rows.len(), elements.len());
    let blocks = reconstruct_visual_paragraphs(&rows);
    assert_eq!(blocks.len(), 7);
    assert_eq!(blocks[1].text, "April 12,2030");
    assert_eq!(blocks[2].fragments.len(), 4);
    assert_eq!(blocks[3].fragments.len(), 3);
    assert!(blocks[2].ocr_readings_disagree);
    assert!(!blocks[3].ocr_readings_disagree);
    assert_eq!(blocks[2].confidence_milli, 980);
    assert_eq!(blocks[4].text, "Thank you.");
    assert_eq!(blocks[5].text, "Sincerely,");
    assert_eq!(blocks[6].text, "A. Example");
    assert_eq!(
        blocks[2].fragment_quads,
        elements[2..6]
            .iter()
            .map(|element| element.quad.unwrap())
            .collect::<Vec<_>>()
    );
    assert!(
        blocks
            .iter()
            .all(|block| block.quad.unwrap().is_within(block.bounds))
    );
}

#[test]
fn dense_product_description_keeps_numbered_items_and_headings_apart() {
    // These box sizes and baseline steps reproduce the two incomplete
    // sentences from the saved keyboard description.
    let elements = [
        ("1. Four precision knobs that", 32, 73, 1011, 24),
        ("rotate 360 degrees for optimal control.", 33, 90, 1009, 21),
        ("2. Three layers with LED indicators.", 32, 105, 1024, 23),
        ("5. It meets the needs of users from", 32, 217, 975, 23),
        ("designers to gamers.", 32, 233, 994, 24),
        ("Specification:", 33, 249, 110, 21),
        ("Name: Mechanical keyboard", 32, 264, 274, 22),
        ("Material: ABS", 32, 280, 150, 21),
    ]
    .map(|(text, x, y, width, height)| {
        let mut row = element(text, x, y, width, height, 980);
        let right = x + width as i32;
        let bottom = y + height as i32;
        row.quad = Some(PhysicalQuad {
            points: [
                PhysicalPoint { x, y },
                PhysicalPoint { x: right, y },
                PhysicalPoint {
                    x: right,
                    y: bottom,
                },
                PhysicalPoint { x, y: bottom },
            ],
        });
        row
    });
    let rows = reconstruct_visual_rows(&elements);
    let blocks = reconstruct_visual_paragraphs(&rows);
    assert_eq!(
        blocks
            .iter()
            .map(|block| block.text.as_str())
            .collect::<Vec<_>>(),
        [
            "1. Four precision knobs that rotate 360 degrees for optimal control.",
            "2. Three layers with LED indicators.",
            "5. It meets the needs of users from designers to gamers.",
            "Specification:",
            "Name: Mechanical keyboard",
            "Material: ABS",
        ]
    );
    assert_eq!(
        blocks[0].fragment_quads,
        [elements[0].quad.unwrap(), elements[1].quad.unwrap()]
    );
    assert_eq!(
        blocks[2].fragments,
        [elements[3].bounds, elements[4].bounds]
    );
}

#[test]
fn numbered_markers_are_not_decimal_values_or_product_labels() {
    let lines = [
        line("1. Connect the device over", 10, 10, 490, 990),
        line("2.4 GHz or a cable.", 10, 30, 300, 980),
        line("2) Select the mode called", 10, 50, 532, 970),
        line("3 layer function.", 10, 70, 290, 960),
        line("(3) Apply the settings.", 10, 90, 320, 950),
    ];
    let result = reconstruct_text(&lines, 650).unwrap();
    assert_eq!(
        result
            .blocks
            .iter()
            .map(|block| block.text.as_str())
            .collect::<Vec<_>>(),
        [
            "1. Connect the device over\n2.4 GHz or a cable.",
            "2) Select the mode called\n3 layer function.",
            "(3) Apply the settings.",
        ]
    );
}

#[test]
fn paragraph_grouping_respects_columns_spacing_and_maximum_line_count() {
    for next in [
        tilted_element("Other column", 720.0, 32.0, 600.0, 11.0),
        tilted_element("Another paragraph", 0.0, 64.0, 600.0, 11.0),
    ] {
        let rows =
            reconstruct_visual_rows(&[tilted_element("Long line", 0.0, 0.0, 600.0, 11.0), next]);
        assert_eq!(reconstruct_visual_paragraphs(&rows).len(), 2);
    }
    let elements = (0..8)
        .map(|index| tilted_element("Long line", 0.0, f64::from(index) * 32.0, 600.0, 11.0))
        .collect::<Vec<_>>();
    let blocks = reconstruct_visual_paragraphs(&reconstruct_visual_rows(&elements));
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].fragments.len(), 6);
    assert_eq!(blocks[1].fragments.len(), 2);
}

#[test]
fn an_increased_baseline_gap_ends_the_paragraph_even_with_padded_ocr_boxes() {
    // OCR box padding can make even a blank-line gap smaller than 1.8 box
    // heights. Compare it with the paragraph's established baseline spacing.
    let elements = [
        tilted_element("Long first line", 0.0, 0.0, 600.0, 11.0),
        tilted_element("Long second line", 0.0, 16.0, 600.0, 11.0),
        tilted_element("Long third line", 0.0, 32.0, 600.0, 11.0),
        tilted_element("Thank you.", 0.0, 62.0, 180.0, 11.0),
    ];
    let blocks = reconstruct_visual_paragraphs(&reconstruct_visual_rows(&elements));
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].fragments.len(), 3);
    assert_eq!(blocks[1].text, "Thank you.");
}

#[test]
fn low_confidence_symbol_is_not_absorbed_into_a_label() {
    let label = element("DAMAGE TYPE", 30, 180, 100, 21, 990);
    let uncertain_symbol = element("&", 133, 184, 9, 15, 420);

    let rows = reconstruct_visual_rows(&[label.clone(), uncertain_symbol.clone()]);

    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].fragments, vec![label.bounds]);
    assert_eq!(rows[1].fragments, vec![uncertain_symbol.bounds]);
}

#[test]
fn semantic_paragraphs_do_not_replace_visual_row_geometry() {
    let reconstructed = reconstruct_text(
        &[
            line("A sentence wraps naturally", 10, 10, 260, 990),
            line("onto one following line.", 10, 30, 230, 980),
        ],
        650,
    )
    .unwrap();

    let rows = reconstruct_visual_rows(&reconstructed.elements);

    assert_eq!(reconstructed.blocks.len(), 1);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].fragments, vec![reconstructed.elements[0].bounds]);
    assert_eq!(rows[1].fragments, vec![reconstructed.elements[1].bounds]);
}

#[test]
fn columns_are_read_top_to_bottom_then_left_to_right() {
    assert_eq!(
        reconstruct_text(&two_columns_shuffled(), 650).unwrap().text,
        "Left one\nLeft two\n\nRight one\nRight two"
    );
}

#[test]
fn a_shifted_heading_is_read_before_the_subtitle_below_it() {
    let mut heading = line("Product title", 337, 94, 127, 999);
    heading.bounds.height = 47;
    let mut subtitle = line("Descriptive subtitle", 74, 143, 273, 997);
    subtitle.bounds.height = 32;

    let document = reconstruct_text(&[subtitle, heading], 350).unwrap();
    let rows = reconstruct_visual_rows(&document.elements);

    assert_eq!(document.text, "Product title\n\nDescriptive subtitle");
    assert_eq!(rows[0].text, "Product title");
    assert_eq!(rows[1].text, "Descriptive subtitle");
}

#[test]
fn staggered_columns_with_overlapping_vertical_spans_are_read_left_to_right() {
    let mut lines = two_columns_shuffled();
    lines[2].bounds.y = -10;

    assert_eq!(
        reconstruct_text(&lines, 650).unwrap().text,
        "Left one\nLeft two\n\nRight one\n\nRight two"
    );
}

#[test]
fn sparse_nonoverlapping_columns_still_read_left_to_right() {
    let lines = [
        line("Right setting", 260, 30, 75, 970),
        line("Left setting", 20, 250, 80, 980),
    ];

    assert_eq!(
        reconstruct_text(&lines, 650).unwrap().text,
        "Left setting\n\nRight setting"
    );
}

#[test]
fn a_visible_discretionary_hyphen_is_removed_when_the_document_confirms_the_spelling() {
    let mut lines = hyphenated("trans-", "lation");
    lines.push(line("translation", 10, 100, 100, 950));
    assert_eq!(
        reconstruct_text(&lines, 650).unwrap().text,
        "translation\n\ntranslation"
    );
}

#[test]
fn a_wrapped_spelling_ignores_evidence_from_another_column() {
    for degrees in [0.0, 12.0] {
        for (x, y, expected) in [
            (420.0, 10.0, "Please re-create the map."),
            (10.0, 100.0, "Please recreate the map."),
        ] {
            let witness = "Pupils recreate at lunch.";
            let lines = [
                tilted_element("Please re-", 10.0, 10.0, 110.0, degrees),
                tilted_element("create the map.", 10.0, 30.0, 160.0, degrees),
                tilted_element(witness, x, y, 190.0, degrees),
            ]
            .map(|element| OcrLine {
                text: element.text,
                bounds: element.bounds,
                quad: element.quad,
                confidence_milli: element.confidence_milli,
                ocr_readings_disagree: element.ocr_readings_disagree,
            });
            let rebuilt = reconstruct_text(&lines, 650).unwrap();
            assert_eq!(rebuilt.text, format!("{expected}\n\n{witness}"));
            assert_eq!(rebuilt.blocks.len(), 2);
            assert_eq!(rebuilt.blocks[0].text, expected);
            let paragraphs =
                reconstruct_visual_paragraphs(&reconstruct_visual_rows(&rebuilt.elements));
            assert_eq!(paragraphs.len(), 2);
            assert_eq!(paragraphs[0].text, expected);
            assert_eq!(paragraphs[0].fragments, [lines[0].bounds, lines[1].bounds]);
            assert_eq!(paragraphs[1].text, witness);
        }
    }
}

fn assert_wrapped_word(lines: [(&str, f64); 2], expected: &str) {
    let [(first, first_width), (second, second_width)] = lines;
    let lines = [
        tilted_element(first, 0.0, 0.0, first_width, 0.0),
        tilted_element(second, 0.0, 26.0, second_width, 0.0),
    ]
    .map(|element| OcrLine {
        text: element.text,
        bounds: element.bounds,
        quad: element.quad,
        confidence_milli: element.confidence_milli,
        ocr_readings_disagree: element.ocr_readings_disagree,
    });
    let reconstructed = reconstruct_text(&lines, 650).unwrap();
    let rows = reconstruct_visual_rows(&reconstructed.elements);
    let paragraphs = reconstruct_visual_paragraphs(&rows);

    assert_eq!(rows.len(), 2);
    assert_eq!(reconstructed.text, expected);
    assert_eq!(paragraphs.len(), 1);
    assert_eq!(paragraphs[0].text, expected);
    assert_eq!(paragraphs[0].fragments, [lines[0].bounds, lines[1].bounds]);
    assert_eq!(
        paragraphs[0].fragment_quads,
        [lines[0].quad.unwrap(), lines[1].quad.unwrap()]
    );
}

#[test]
fn wrapped_compound_keeps_its_visible_hyphen_in_context_and_translation() {
    assert_wrapped_word(
        [("two-", 38.0), ("factor authentication", 176.0)],
        "two-factor authentication",
    );
}

#[test]
fn a_soft_hyphen_disappears_at_a_line_break_in_context_and_translation() {
    assert_wrapped_word([("trans\u{00AD}", 45.0), ("lation", 47.0)], "translation");
}

#[test]
fn adjacent_chinese_characters_form_one_word_without_an_inserted_space() {
    let elements = [
        tilted_element("中", 0.0, 0.0, 18.0, 0.0),
        tilted_element("文", 20.0, 0.0, 18.0, 0.0),
    ];
    let rows = reconstruct_visual_rows(&elements);

    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "中文");
    assert_eq!(rows[0].fragments, [elements[0].bounds, elements[1].bounds]);
}

#[test]
fn identifier_like_hyphenation_is_preserved() {
    assert_eq!(
        reconstruct_text(&hyphenated("Ctrl-", "Enter"), 650)
            .unwrap()
            .text,
        "Ctrl-\nEnter"
    );
}

#[test]
fn paragraph_gap_is_preserved_inside_one_column() {
    let lines = vec![
        line("First paragraph", 10, 10, 140, 900),
        line("Second paragraph", 10, 60, 150, 900),
    ];
    assert_eq!(
        reconstruct_text(&lines, 650).unwrap().text,
        "First paragraph\n\nSecond paragraph"
    );
}

#[test]
fn reconstructed_blocks_keep_reading_order_geometry_and_confidence() {
    let reconstructed = reconstruct_text(&two_columns_shuffled(), 650).unwrap();

    assert_eq!(reconstructed.blocks.len(), 2);
    assert_eq!(reconstructed.blocks[0].text, "Left one\nLeft two");
    assert_eq!(reconstructed.blocks[0].bounds.x, 20);
    assert_eq!(reconstructed.blocks[0].bounds.y, 10);
    assert_eq!(reconstructed.blocks[0].bounds.width, 80);
    assert_eq!(reconstructed.blocks[0].bounds.height, 50);
    assert_eq!(reconstructed.blocks[0].confidence_milli, 920);
    assert_eq!(reconstructed.blocks[1].text, "Right one\nRight two");
}

#[test]
fn low_confidence_noise_is_not_translated() {
    assert_eq!(
        reconstruct_text(&[line("noise", 0, 0, 20, 200)], 650),
        Err(OcrFailureKind::NoText)
    );
}

#[test]
fn whitespace_only_regions_are_not_text() {
    assert_eq!(
        reconstruct_text(&[line("  \n ", 0, 0, 20, 990)], 650),
        Err(OcrFailureKind::NoText)
    );
}

#[test]
fn dense_list_items_become_separate_semantic_blocks() {
    let lines = vec![
        line("- First item begins here", 10, 10, 480, 990),
        line("and continues on the next rendered line.", 10, 30, 500, 980),
        line(
            "- Second item begins without a paragraph gap",
            10,
            50,
            520,
            970,
        ),
        line("and also wraps onto a second line.", 10, 70, 430, 960),
        line("• Third item uses a round bullet", 10, 90, 410, 950),
        line("with its own continuation.", 10, 110, 350, 940),
    ];

    let reconstructed = reconstruct_text(&lines, 650).unwrap();

    assert_eq!(reconstructed.blocks.len(), 3);
    assert_eq!(
        reconstructed.blocks[0].text,
        "- First item begins here\nand continues on the next rendered line."
    );
    assert_eq!(
        reconstructed.blocks[0].bounds,
        PhysicalRect {
            x: 10,
            y: 10,
            width: 500,
            height: 38,
        }
    );
    assert_eq!(
        reconstructed.blocks[1].text,
        "- Second item begins without a paragraph gap\nand also wraps onto a second line."
    );
    assert_eq!(reconstructed.blocks[1].bounds.y, 50);
    assert_eq!(
        reconstructed.blocks[2].text,
        "• Third item uses a round bullet\nwith its own continuation."
    );
}

#[test]
fn dense_column_is_bounded_without_splitting_a_wrapped_pair() {
    let lines = (0..14)
        .map(|index| {
            line(
                &format!("Dense rendered line {index}"),
                10,
                10 + index * 20,
                420,
                990,
            )
        })
        .collect::<Vec<_>>();

    let reconstructed = reconstruct_text(&lines, 650).unwrap();

    assert_eq!(
        reconstructed
            .blocks
            .iter()
            .map(|block| block.text.lines().count())
            .collect::<Vec<_>>(),
        vec![6, 6, 2]
    );
    assert_eq!(reconstructed.blocks[0].bounds.y, 10);
    assert_eq!(reconstructed.blocks[1].bounds.y, 130);
    assert_eq!(reconstructed.blocks[2].bounds.y, 250);
}

#[test]
fn lexical_hyphen_pair_never_pushes_a_dense_block_past_the_limit() {
    let lines = vec![
        line("Dense rendered line 0", 10, 10, 420, 990),
        line("Dense rendered line 1", 10, 30, 420, 990),
        line("Dense rendered line 2", 10, 50, 420, 990),
        line("Dense rendered line 3", 10, 70, 420, 990),
        line("Dense rendered line 4", 10, 90, 420, 990),
        line("trans\u{00AD}", 10, 110, 420, 990),
        line("lation", 10, 130, 420, 990),
        line("Dense rendered line 7", 10, 150, 420, 990),
    ];

    let reconstructed = reconstruct_text(&lines, 650).unwrap();

    assert!(
        reconstructed
            .blocks
            .iter()
            .all(|block| block.text.lines().count() <= 6)
    );
    assert!(
        reconstructed
            .blocks
            .iter()
            .any(|block| block.text.contains("translation"))
    );
    assert_eq!(reconstructed.blocks.len(), 2);
    assert_eq!(
        reconstructed.blocks[0].text,
        (0..5)
            .map(|index| format!("Dense rendered line {index}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(reconstructed.blocks[1].text.starts_with("translation"));
}

#[test]
fn ordinary_wrapped_paragraph_remains_one_block() {
    let reconstructed = reconstruct_text(
        &[
            line("A sentence wraps naturally", 10, 10, 260, 990),
            line("onto one following line.", 10, 30, 230, 990),
        ],
        650,
    )
    .unwrap();

    assert_eq!(reconstructed.blocks.len(), 1);
    assert_eq!(
        reconstructed.blocks[0].text,
        "A sentence wraps naturally\nonto one following line."
    );
}

#[test]
fn semantic_paragraph_keeps_each_ocr_line_as_a_display_element() {
    let reconstructed = reconstruct_text(
        &[
            line("A sentence wraps naturally", 10, 10, 260, 990),
            line("onto one following line.", 10, 30, 230, 980),
        ],
        650,
    )
    .unwrap();

    assert_eq!(reconstructed.blocks.len(), 1);
    assert_eq!(reconstructed.elements.len(), 2);
    assert_eq!(reconstructed.elements[0].text, "A sentence wraps naturally");
    assert_eq!(
        reconstructed.elements[0].bounds,
        PhysicalRect {
            x: 10,
            y: 10,
            width: 260,
            height: 18,
        }
    );
    assert_eq!(reconstructed.elements[1].text, "onto one following line.");
    assert_eq!(reconstructed.elements[1].bounds.y, 30);
    assert_eq!(reconstructed.elements[1].confidence_milli, 980);
}

#[test]
fn nimbus_style_card_does_not_turn_rows_and_standalone_values_into_one_mask() {
    let reconstructed = reconstruct_text(
        &[
            line("RADIUS: 450", 34, 276, 118, 990),
            line("HITS TO DESTROY: 8", 34, 300, 172, 985),
            line("CREEP HITS TO DESTROY: 16", 34, 324, 224, 980),
            line("45", 54, 366, 24, 995),
            line("275", 610, 366, 38, 995),
            line(
                "Where the thunder god's ire grows, storm clouds quickly gather.",
                34,
                408,
                520,
                970,
            ),
        ],
        650,
    )
    .unwrap();

    assert!(reconstructed.blocks.len() < reconstructed.elements.len());
    assert_eq!(reconstructed.elements.len(), 6);
    let forty_five = reconstructed
        .elements
        .iter()
        .find(|element| element.text == "45")
        .unwrap();
    let two_seventy_five = reconstructed
        .elements
        .iter()
        .find(|element| element.text == "275")
        .unwrap();
    assert_eq!(forty_five.bounds.width, 24);
    assert_eq!(two_seventy_five.bounds.x, 610);
    assert!(
        reconstructed
            .elements
            .iter()
            .all(|element| element.bounds.height == 18)
    );
}
