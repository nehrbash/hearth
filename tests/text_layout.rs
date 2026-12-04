use hearth::text::{Label, fully_visible, layout_json};
use serde_json::{Value, json};
use std::{io::Write, process::Command};

fn layout(items: Value) -> Value {
    let (reply, ok) = layout_json(json!({ "items": items }).to_string().as_bytes());
    assert!(ok, "request rejected: {reply}");
    reply
}

fn one(text: &str, width: f64, size: f64) -> Value {
    layout(json!([{"text": text, "width": width, "font_size": size}]))["items"][0].clone()
}

fn one_with_carets(text: &str, width: f64, size: f64) -> Value {
    layout(json!([{"text": text, "width": width, "font_size": size, "carets": true}]))["items"][0]
        .clone()
}

fn lines(item: &Value) -> Vec<String> {
    item["lines"]
        .as_array()
        .unwrap_or_else(|| panic!("no lines in {item}"))
        .iter()
        .map(|l| l.as_str().unwrap_or_default().to_owned())
        .collect()
}

fn visible(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

fn assert_complete(text: &str, item: &Value, width: f64) {
    assert_eq!(item["ok"], true, "{item}");
    let lines = lines(item);
    assert_eq!(visible(&lines.concat()), visible(text), "{item}");
    for w in item["widths"].as_array().into_iter().flatten() {
        assert!(w.as_f64().is_some_and(|w| w <= width + 0.01), "{item}");
    }
    assert_eq!(item["widths"].as_array().map(Vec::len), Some(lines.len()));
    let node_height = item["node_height"].as_f64().unwrap_or_default();
    assert!(
        node_height >= item["line_height"].as_f64().unwrap_or(f64::MAX),
        "{item}"
    );
    for ink in item["ink"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| !i.is_null())
    {
        let edge = |i: usize| ink[i].as_f64().unwrap_or(f64::NAN);
        assert!(
            edge(0) >= 0.0 && edge(1) >= 0.0 && edge(2) <= width.floor() && edge(3) <= node_height,
            "painted outside: {item}"
        );
    }
    // The renderer's own clip check must agree for every painted line.
    let size = (item["line_height"].as_f64().unwrap_or_default() / 1.35).round() as f32;
    for (line, ink) in lines
        .iter()
        .zip(item["ink"].as_array().into_iter().flatten())
    {
        let label = Label::new(
            line.as_str(),
            [0.0, 0.0, width as f32, node_height as f32],
            size,
            [255; 4],
        );
        assert!(
            ink.is_null() || fully_visible(&label).unwrap_or(false),
            "native clip cuts {line:?}: {item}"
        );
    }
}

#[test]
fn wide_glyphs_wrap_by_measured_advance_not_character_count() {
    let wide = one(&"W".repeat(40), 200.0, 14.0);
    let narrow = one(&"!".repeat(40), 200.0, 14.0);
    assert_complete(&"W".repeat(40), &wide, 200.0);
    assert_complete(&"!".repeat(40), &narrow, 200.0);
    assert!(lines(&wide).len() > lines(&narrow).len(), "{wide} {narrow}");
    assert!((wide["line_height"].as_f64().unwrap_or_default() - 14.0 * 1.35).abs() < 0.01);
    let height = lines(&wide).len() as f64 * wide["line_height"].as_f64().unwrap_or_default();
    assert!((wide["height"].as_f64().unwrap_or_default() - height).abs() < 0.01);
}

#[test]
fn words_wrap_at_spaces_and_hard_newlines_are_kept() {
    let text = "Ship build a2 to production now?\n\nYes or no";
    let item = one(text, 120.0, 14.0);
    assert_complete(text, &item, 120.0);
    let inset = " ".repeat(item["inset"].as_u64().unwrap_or_default() as usize);
    let lines = lines(&item);
    assert!(lines.contains(&String::new()), "blank line kept: {lines:?}");
    let bare: Vec<_> = lines
        .iter()
        .map(|l| l.strip_prefix(inset.as_str()).unwrap_or(l))
        .collect();
    assert!(
        bare.iter().all(|l| *l == l.trim()),
        "wrap whitespace dropped: {lines:?}"
    );
    assert!(bare.iter().any(|l| l.starts_with("Yes")));
}

#[test]
fn unbroken_paths_and_urls_wrap_at_graphemes() {
    let text = "/home/user/src/hearth/target/debug/really/long/path/without/spaces/file.png https://example.com/a/very/long/url?with=query&and=more";
    let item = one(text, 90.0, 13.0);
    assert_complete(text, &item, 90.0);
    assert!(lines(&item).len() > 4);
}

#[test]
fn combining_marks_and_scripts_stay_whole() {
    let text = "e\u{301}".repeat(30) + " Ελληνικά ελληνικά кириллица";
    let item = one(&text, 60.0, 16.0);
    assert_complete(&text, &item, 60.0);
    for line in lines(&item) {
        assert!(
            !line.starts_with('\u{301}'),
            "combining mark split from its base: {line:?}"
        );
    }
}

#[test]
fn emoji_sequences_share_measured_and_rendered_bounds() {
    for text in ["deploy 🚀 now", "🌳 🌲 🍄", "👩🏽‍💻 🇺🇸"] {
        let item = one(text, 100.0, 16.0);
        assert_complete(text, &item, 100.0);
    }
}

#[test]
fn unavailable_glyph_is_an_explicit_error() {
    let item = one("missing \u{10ffff} glyph", 300.0, 14.0);
    assert_eq!(item["ok"], false, "{item}");
    assert_eq!(item["error"], "missing-glyph");
    assert!(
        item["message"]
            .as_str()
            .is_some_and(|m| m.contains("U+10FFFF") && !m.contains('\u{10ffff}')),
        "{item}"
    );
}

#[test]
fn empty_text_is_one_empty_line() {
    let item = one("", 100.0, 14.0);
    assert_eq!(item["ok"], true);
    assert_eq!(lines(&item), [""]);
}

#[test]
fn a_grapheme_wider_than_the_width_cannot_fit() {
    let item = one("W", 2.0, 40.0);
    assert_eq!(item["ok"], false, "{item}");
    assert_eq!(item["error"], "cannot-fit");
    let fits = one("Wide", 30.0, 14.0);
    assert_complete("Wide", &fits, 30.0);
}

#[test]
fn batches_keep_order_and_item_errors_do_not_fail_the_batch() {
    let reply = layout(json!([
        {"text": "first", "width": 200, "font_size": 14},
        {"text": "W", "width": 1, "font_size": 100},
        {"text": "third", "width": 200, "font_size": 20}
    ]));
    let items = reply["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(items.len(), 3);
    assert_eq!(lines(&items[0]), ["first"]);
    assert_eq!(items[1]["error"], "cannot-fit");
    assert_eq!(lines(&items[2]), ["third"]);
}

#[test]
fn caret_geometry_uses_shaped_grapheme_boundaries_across_wrapped_lines() {
    let text = "Wii e\u{301} fine words here";
    assert!(one(text, 72.0, 16.0).get("carets").is_none());
    let item = one_with_carets(text, 72.0, 16.0);
    assert_eq!(item["ok"], true, "{item}");
    let lines = lines(&item);
    let carets = item["carets"].as_array().expect("caret lines");
    assert_eq!(carets.len(), lines.len());
    for geometry in carets {
        let start = geometry["start"].as_u64().expect("source start") as usize;
        let end = geometry["end"].as_u64().expect("source end") as usize;
        let points = geometry["points"].as_array().expect("caret points");
        assert!(!points.is_empty(), "{geometry}");
        assert_eq!(
            points.first().and_then(|point| point[0].as_u64()),
            Some(start as u64)
        );
        assert_eq!(
            points.last().and_then(|point| point[0].as_u64()),
            Some(end as u64)
        );
        assert!(points.iter().all(|point| {
            point[0].as_u64().is_some() && point[1].as_f64().is_some_and(f64::is_finite)
        }));
        let indexes: Vec<_> = points
            .iter()
            .filter_map(|point| point[0].as_u64())
            .collect();
        assert!(
            indexes.windows(2).all(|pair| pair[0] < pair[1]),
            "{geometry}"
        );
        assert!(end <= text.chars().count(), "{geometry}");
    }
    let first = carets[0]["points"]
        .as_array()
        .expect("first line caret points");
    let advances: Vec<_> = first
        .windows(2)
        .map(|pair| {
            (pair[1][1].as_f64().expect("next caret x") - pair[0][1].as_f64().expect("caret x"))
                .abs()
        })
        .collect();
    assert!(
        advances
            .windows(2)
            .any(|pair| (pair[0] - pair[1]).abs() > 1.0),
        "{advances:?}"
    );
}

#[test]
fn editor_layout_preserves_whitespace_and_its_caret_positions() {
    for (text, width) in [("hello ", 300.0), ("   ", 300.0), ("hello  world  ", 50.0)] {
        let item = one_with_carets(text, width, 13.0);
        assert_eq!(item["ok"], true, "{item}");
        assert_eq!(lines(&item).concat(), text);
        let positions: Vec<_> = item["carets"]
            .as_array()
            .expect("caret rows")
            .iter()
            .flat_map(|row| row["points"].as_array().expect("caret points"))
            .map(|point| point[0].as_u64().expect("source index"))
            .collect();
        for index in 0..=text.chars().count() as u64 {
            assert!(
                positions.contains(&index),
                "Missing caret {index} in {item}"
            );
        }
    }
}

#[test]
fn caret_source_indexes_count_crlf_characters() {
    let text = "a\r\nb\r\nc";
    let item = one_with_carets(text, 300.0, 13.0);
    assert_eq!(item["ok"], true, "{item}");
    let carets = item["carets"].as_array().expect("caret lines");
    let spans: Vec<_> = carets
        .iter()
        .map(|line| {
            (
                line["start"].as_u64().expect("line start"),
                line["end"].as_u64().expect("line end"),
            )
        })
        .collect();
    assert_eq!(spans, [(0, 1), (3, 4), (6, 7)]);
    assert!(carets.iter().all(|line| {
        line["points"]
            .as_array()
            .is_some_and(|points| points.iter().all(|point| point[0].as_u64().is_some()))
    }));
}

#[test]
fn malformed_and_out_of_range_requests_are_rejected() {
    for request in [
        json!({}),
        json!({"items": []}),
        json!({"items": [{"text": "x", "width": 0, "font_size": 14}]}),
        json!({"items": [{"text": "x", "width": 100, "font_size": 0}]}),
        json!({"items": [{"text": "x", "width": 100, "font_size": 1000}]}),
        json!({"items": [{"text": "x", "width": 9000, "font_size": 14}]}),
        json!({"items": [{"text": "x", "width": "100", "font_size": 14}]}),
        json!({"items": [{"text": "a\u{7}b", "width": 100, "font_size": 14}]}),
        json!({"items": [{"text": "x".repeat(262_145), "width": 100, "font_size": 14}]}),
        json!({"items": vec![json!({"text": "x", "width": 100, "font_size": 14}); 513]}),
    ] {
        let (reply, ok) = layout_json(request.to_string().as_bytes());
        assert!(!ok, "{request}");
        assert_eq!(reply["error"], "bad-request");
    }
    let (reply, ok) = layout_json(b"not json");
    assert!(!ok);
    assert_eq!(reply["ok"], false);
}

#[test]
fn command_reads_stdin_and_reports_exit_status() -> anyhow::Result<()> {
    let run = |input: &[u8]| -> anyhow::Result<(bool, Value)> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hearth"))
            .arg("text-layout")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .map(|mut s| s.write_all(input))
            .transpose()?;
        let output = child.wait_with_output()?;
        Ok((
            output.status.success(),
            serde_json::from_slice(&output.stdout)?,
        ))
    };
    let (ok, reply) = run(br#"{"items":[{"text":"Name your build","width":80,"font_size":14}]}"#)?;
    assert!(ok);
    assert_complete("Name your build", &reply["items"][0], 80.0);
    let (ok, reply) = run(b"{}")?;
    assert!(!ok);
    assert_eq!(reply["error"], "bad-request");
    Ok(())
}

#[test]
fn hard_line_indentation_is_kept_but_wrap_whitespace_is_not() {
    let text = "Options:\n    - keep the four leading spaces\n\tand this tab";
    let item = one(text, 400.0, 14.0);
    assert_complete(text, &item, 400.0);
    assert_eq!(
        lines(&item),
        [
            "Options:",
            "    - keep the four leading spaces",
            "\tand this tab"
        ]
    );
    let wrapped = one("    alpha beta gamma delta epsilon zeta", 120.0, 14.0);
    assert_complete("alpha beta gamma delta epsilon zeta", &wrapped, 120.0);
    let lines = lines(&wrapped);
    assert!(lines[0].starts_with("    alpha"), "{lines:?}");
    assert!(lines[1..].iter().all(|l| !l.starts_with(' ')), "{lines:?}");
}

#[test]
fn explicit_empty_lines_survive_at_start_middle_and_end() {
    let item = one("\nmiddle\n\n\nend\n", 200.0, 14.0);
    assert_eq!(lines(&item), ["", "middle", "", "", "end", ""]);
    assert_eq!(one("\n", 200.0, 14.0)["lines"], json!(["", ""]));
}

#[test]
fn right_to_left_text_wraps_completely() {
    for text in [
        "שלום עולם זה טקסט ארוך בעברית",
        "مرحبا بالعالم هذا نص عربي طويل",
        "Hearth עברית mixed العربية",
    ] {
        let item = one(text, 90.0, 16.0);
        assert_complete(text, &item, 90.0);
        assert!(lines(&item).len() > 1, "{item}");
    }
}

#[test]
fn painted_overhang_is_checked_not_only_advances() {
    // A glyph whose ink extends past its advance must not be accepted at its advance width.
    let mut rejected = Vec::new();
    for c in ["f", "j", "y", "T", "V", "W", "Y", "r", "/"] {
        let wide = one(c, 400.0, 48.0);
        let advance = wide["widths"][0].as_f64().unwrap_or_default();
        let right = wide["ink"][0][2].as_f64().unwrap_or_default();
        let at_advance = one(c, advance.ceil(), 48.0);
        if right > advance.ceil() {
            assert_eq!(at_advance["error"], "cannot-fit", "{c}: {at_advance}");
            rejected.push(c);
        } else {
            assert_complete(c, &at_advance, advance.ceil());
        }
    }
    assert!(
        !rejected.is_empty(),
        "no glyph with right ink overhang among the probes"
    );
}

#[test]
fn left_ink_overhang_gets_a_uniform_measured_inset() {
    let text = "Take control of the job\nyes\nTry it";
    let item = one(text, 120.0, 14.0);
    assert_complete(text, &item, 120.0);
    let inset = item["inset"].as_u64().unwrap_or_default() as usize;
    assert!(inset > 0, "T ink starts left of the origin: {item}");
    assert!(item["inset_width"].as_f64().unwrap_or_default() > 0.0);
    assert_eq!(item["fully_visible"], true);
    assert_eq!(item["left_overhang"], 0);
    for line in lines(&item) {
        assert!(line.starts_with(&" ".repeat(inset)), "{line:?}");
        assert!(!line[inset..].starts_with(' '), "{line:?}");
    }
    let plain = one("control", 300.0, 14.0);
    assert_complete("control", &plain, 300.0);
    assert_eq!(plain["inset"], 0);
    assert_eq!(lines(&plain), ["control"]);
}

#[test]
fn combining_sequences_are_never_split_at_any_width() {
    let text = "a\u{301}\u{323}e\u{301}o\u{308}".repeat(6);
    for width in [8.0, 12.0, 20.0, 37.0, 64.0] {
        let item = one(&text, width, 16.0);
        if item["ok"] == true {
            assert_complete(&text, &item, width);
            for line in lines(&item) {
                assert!(
                    !line.starts_with(['\u{301}', '\u{323}', '\u{308}']),
                    "{width}: {line:?}"
                );
            }
        } else {
            assert_eq!(item["error"], "cannot-fit", "{item}");
        }
    }
}

#[test]
fn sixteen_kib_items_are_accepted_and_every_line_fits_a_native_label() {
    let words = "\u{00e9}t\u{00e9} ".repeat(16 * 1024 / 6) + &"x".repeat(16 * 1024 % 6);
    let unbroken = "y".repeat(16 * 1024);
    for text in [words, unbroken] {
        assert_eq!(text.len(), 16 * 1024);
        let item = one(&text, 8192.0, 4.0);
        assert_complete(&text, &item, 8192.0);
        let wrapped = lines(&item);
        assert!(
            wrapped.len() > 1,
            "16 KiB must split below the native label limit"
        );
        assert!(wrapped.iter().all(|line| line.len() <= 4096));
    }
}

#[test]
fn a_full_effect_payload_is_accepted_and_bounded_in_time() {
    let unit = "(effect-propose! 'build \"Type: T Y j \u{00e9}\u{0301}\")\n    ";
    let mut payload = unit.repeat(196_608 / unit.len() + 1);
    payload.truncate(196_608);
    let started = std::time::Instant::now();
    let item = one(&payload, 300.0, 14.0);
    assert_complete(&payload, &item, 300.0);
    let paragraph = "Approve this step? ".repeat(196_608 / 19);
    let wrapped = one(&paragraph, 300.0, 14.0);
    assert_complete(&paragraph, &wrapped, 300.0);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(60),
        "{:?}",
        started.elapsed()
    );
    let (reply, ok) = layout_json(
        json!({"items": [{"text": " ".repeat(262_144), "width": 300, "font_size": 14}]})
            .to_string()
            .as_bytes(),
    );
    assert!(ok, "{reply}");
}
