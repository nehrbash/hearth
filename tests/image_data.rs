use hearth::{
    image_data::{
        MAX_CROP_PNG, MAX_PNG_BASE64, MAX_PNG_BYTES, base64_decode, base64_encode, crop_png,
        decode_cached, decode_png_rgba, png_dimensions,
    },
    interactive::{InteractiveScene, validate_nodes},
};
use png::{BitDepth, ColorType};
use serde_json::{Value, json};

fn encode(
    width: u32,
    height: u32,
    color: ColorType,
    depth: BitDepth,
    setup: impl FnOnce(&mut png::Encoder<&mut Vec<u8>>),
    data: &[u8],
) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, width, height);
    encoder.set_color(color);
    encoder.set_depth(depth);
    setup(&mut encoder);
    let mut writer = encoder.write_header().expect("header");
    writer.write_image_data(data).expect("data");
    writer.finish().expect("finish");
    bytes
}

fn plain(width: u32, height: u32, color: ColorType, depth: BitDepth, data: &[u8]) -> Vec<u8> {
    encode(width, height, color, depth, |_| {}, data)
}

fn solid(width: u32, height: u32, rgb: [u8; 3]) -> Vec<u8> {
    let data: Vec<u8> = (0..width * height).flat_map(|_| rgb).collect();
    plain(width, height, ColorType::Rgb, BitDepth::Eight, &data)
}

fn seeded_noise(len: usize, mut seed: u64) -> Vec<u8> {
    (0..len)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 24) as u8
        })
        .collect()
}

fn be32(bytes: &[u8], at: usize) -> usize {
    u32::from_be_bytes(bytes[at..at + 4].try_into().expect("four bytes")) as usize
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                crc >> 1 ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// Offset of the first `kind` chunk (its length field).
fn chunk(bytes: &[u8], kind: &[u8; 4]) -> usize {
    let mut at = 8;
    while at + 8 <= bytes.len() {
        let len = be32(bytes, at);
        if &bytes[at + 4..at + 8] == kind {
            return at;
        }
        at += 12 + len;
    }
    panic!("no {kind:?} chunk")
}

fn refresh_crc(bytes: &mut [u8], at: usize) {
    let len = be32(bytes, at);
    let crc = crc32(&bytes[at + 4..at + 8 + len]);
    bytes[at + 8 + len..at + 12 + len].copy_from_slice(&crc.to_be_bytes());
}

fn error(bytes: &[u8], width: u32, height: u32) -> String {
    format!(
        "{:#}",
        decode_png_rgba(bytes, width, height).expect_err("must be rejected")
    )
}

fn node(key: &str, png: &[u8], width: u32, height: u32) -> Value {
    json!({"key":key,"kind":"image","bounds":[0,0,64,64],
        "image":{"width":width,"height":height,"png":base64_encode(png)}})
}

#[test]
fn base64_is_strict_rfc4648() {
    for (raw, text) in [
        ("", ""),
        ("f", "Zg=="),
        ("fo", "Zm8="),
        ("foo", "Zm9v"),
        ("foob", "Zm9vYg=="),
        ("fooba", "Zm9vYmE="),
        ("foobar", "Zm9vYmFy"),
    ] {
        assert_eq!(base64_encode(raw.as_bytes()), text);
        assert_eq!(base64_decode(text).ok().as_deref(), Some(raw.as_bytes()));
    }
    let bytes: Vec<u8> = (0..=255).collect();
    assert_eq!(base64_decode(&base64_encode(&bytes)).ok(), Some(bytes));
    for bad in [
        "Zg=",
        "Zg",
        "Zh==",
        "Zm9=",
        "Zg==Zg==",
        "=Zg=",
        "Z===",
        " Zg==",
        "Zg==\n",
        "Zm-v",
        "Zm_v",
        "Zm9v\u{e9}",
    ] {
        assert!(base64_decode(bad).is_err(), "{bad:?} accepted");
    }
}

#[test]
fn every_png_colour_type_and_depth_decodes_to_the_same_rgba() {
    // Grey levels, palette and alpha each scaled exactly as libpng's expand + strip16 would.
    let gray = |depth: u8, values: &[u16]| -> Vec<u8> {
        values
            .iter()
            .flat_map(|&v| {
                let g = match depth {
                    16 => (v >> 8) as u8,
                    d => (u32::from(v) * 255 / ((1 << d) - 1)) as u8,
                };
                [g, g, g, 255]
            })
            .collect()
    };
    let pack = |depth: u8, values: &[u16]| -> Vec<u8> {
        match depth {
            16 => values.iter().flat_map(|v| v.to_be_bytes()).collect(),
            8 => values.iter().map(|&v| v as u8).collect(),
            d => {
                let per = 8 / d as usize;
                values
                    .chunks(per)
                    .map(|c| {
                        c.iter().enumerate().fold(0u8, |b, (i, &v)| {
                            b | (v as u8) << (8 - d as usize * (i + 1))
                        })
                    })
                    .collect()
            }
        }
    };
    for (depth, bit) in [
        (1, BitDepth::One),
        (2, BitDepth::Two),
        (4, BitDepth::Four),
        (8, BitDepth::Eight),
        (16, BitDepth::Sixteen),
    ] {
        let max = if depth == 16 {
            65535
        } else {
            (1u32 << depth) - 1
        };
        let values: Vec<u16> = (0..8).map(|i| (i * max / 7) as u16).collect();
        let png = plain(8, 1, ColorType::Grayscale, bit, &pack(depth, &values));
        assert_eq!(
            decode_png_rgba(&png, 8, 1).ok(),
            Some(gray(depth, &values)),
            "grey {depth}"
        );
    }
    let rgba16: Vec<u8> = [0x1234u16, 0xABCD, 0x00FF, 0x8000]
        .iter()
        .flat_map(|v| v.to_be_bytes())
        .collect();
    assert_eq!(
        decode_png_rgba(
            &plain(1, 1, ColorType::Rgba, BitDepth::Sixteen, &rgba16),
            1,
            1
        )
        .ok(),
        Some(vec![0x12, 0xAB, 0x00, 0x80])
    );
    assert_eq!(
        decode_png_rgba(
            &plain(1, 1, ColorType::Rgb, BitDepth::Sixteen, &rgba16[..6]),
            1,
            1
        )
        .ok(),
        Some(vec![0x12, 0xAB, 0x00, 0xFF])
    );
    assert_eq!(
        decode_png_rgba(
            &plain(
                2,
                1,
                ColorType::Rgba,
                BitDepth::Eight,
                &[1, 2, 3, 4, 5, 6, 7, 8]
            ),
            2,
            1
        )
        .ok(),
        Some(vec![1, 2, 3, 4, 5, 6, 7, 8])
    );
    assert_eq!(
        decode_png_rgba(
            &plain(1, 1, ColorType::Rgb, BitDepth::Eight, &[9, 8, 7]),
            1,
            1
        )
        .ok(),
        Some(vec![9, 8, 7, 255])
    );
    assert_eq!(
        decode_png_rgba(
            &plain(
                2,
                1,
                ColorType::GrayscaleAlpha,
                BitDepth::Eight,
                &[10, 20, 30, 40]
            ),
            2,
            1
        )
        .ok(),
        Some(vec![10, 10, 10, 20, 30, 30, 30, 40])
    );
    assert_eq!(
        decode_png_rgba(
            &plain(
                1,
                1,
                ColorType::GrayscaleAlpha,
                BitDepth::Sixteen,
                &[0xAA, 1, 0x55, 2]
            ),
            1,
            1
        )
        .ok(),
        Some(vec![0xAA, 0xAA, 0xAA, 0x55])
    );
    let palette = [255, 0, 0, 0, 255, 0, 0, 0, 255, 9, 9, 9];
    for (depth, bit) in [
        (1, BitDepth::One),
        (2, BitDepth::Two),
        (4, BitDepth::Four),
        (8, BitDepth::Eight),
    ] {
        let entries: u16 = if depth == 1 { 2 } else { 4 };
        let values: Vec<u16> = (0..8).map(|i| i % entries).collect();
        let expected: Vec<u8> = values
            .iter()
            .flat_map(|&v| {
                let p = &palette[v as usize * 3..v as usize * 3 + 3];
                [p[0], p[1], p[2], if v == 1 { 77 } else { 255 }]
            })
            .collect();
        let png = encode(
            8,
            1,
            ColorType::Indexed,
            bit,
            |e| {
                e.set_palette(palette[..entries as usize * 3].to_vec());
                e.set_trns(vec![255, 77]);
            },
            &pack(depth, &values),
        );
        assert_eq!(
            decode_png_rgba(&png, 8, 1).ok(),
            Some(expected),
            "palette {depth}"
        );
    }
    let keyed = encode(
        2,
        1,
        ColorType::Rgb,
        BitDepth::Eight,
        |e| e.set_trns(vec![0, 1, 0, 2, 0, 3]),
        &[1, 2, 3, 4, 5, 6],
    );
    assert_eq!(
        decode_png_rgba(&keyed, 2, 1).ok(),
        Some(vec![1, 2, 3, 0, 4, 5, 6, 255])
    );
    let fixture = |name: &str| std::fs::read(format!("fixtures/{name}")).expect("fixture");
    assert_eq!(
        decode_png_rgba(&fixture("image-adam7-16x11.png"), 16, 11).ok(),
        decode_png_rgba(&fixture("image-plain-16x11.png"), 16, 11).ok(),
        "Adam7 interlacing must not change pixels"
    );
    let photo = fixture("image-egret-320x213.png");
    assert!(photo.len() <= MAX_PNG_BYTES);
    assert_eq!(png_dimensions(&photo).ok(), Some((320, 213)));
    assert_eq!(
        decode_png_rgba(&photo, 320, 213).map(|p| p.len()).ok(),
        Some(320 * 213 * 4)
    );
}

#[test]
fn corrupt_truncated_and_oversized_pngs_are_refused_before_allocation() {
    let good = solid(4, 4, [10, 20, 30]);
    assert!(decode_png_rgba(&good, 4, 4).is_ok());

    let mut crc = good.clone();
    let idat = chunk(&crc, b"IDAT");
    let len = be32(&crc, idat);
    crc[idat + 8 + len] ^= 0x40;
    assert!(error(&crc, 4, 4).contains("CRC"), "{}", error(&crc, 4, 4));

    let mut header_crc = good.clone();
    header_crc[29] ^= 1;
    assert!(decode_png_rgba(&header_crc, 4, 4).is_err());

    // Damage the zlib stream itself but keep a valid chunk CRC.
    let mut zlib = good.clone();
    for byte in &mut zlib[idat + 10..idat + 8 + len] {
        *byte = !*byte;
    }
    refresh_crc(&mut zlib, idat);
    assert!(decode_png_rgba(&zlib, 4, 4).is_err());

    let iend = chunk(&good, b"IEND");
    assert!(
        decode_png_rgba(&good[..iend], 4, 4).is_err(),
        "missing IEND"
    );
    assert!(
        decode_png_rgba(&good[..idat + 10], 4, 4).is_err(),
        "cut IDAT"
    );
    assert!(error(&good[1..], 4, 4).contains("signature"));
    assert!(error(b"", 4, 4).contains("signature"));

    assert!(error(&good, 4, 5).contains("declares 4x5"));
    assert!(error(&solid(1025, 1, [0; 3]), 1025, 1).contains("1..1024"));

    // A forged header claiming 60000x60000 is refused from IHDR alone.
    let mut forged = good.clone();
    forged[16..24].copy_from_slice(&[0, 0, 0xEA, 0x60, 0, 0, 0xEA, 0x60]);
    refresh_crc(&mut forged, 8);
    assert!(error(&forged, 60000, 60000).contains("1..1024"));

    let noise = seeded_noise(200 * 200 * 3, 7);
    let big = plain(200, 200, ColorType::Rgb, BitDepth::Eight, &noise);
    assert!(big.len() > MAX_PNG_BYTES);
    assert!(error(&big, 200, 200).contains(&MAX_PNG_BYTES.to_string()));

    let animated = encode(
        1,
        1,
        ColorType::Rgb,
        BitDepth::Eight,
        |e| e.set_animated(1, 0).expect("apng"),
        &[1, 2, 3],
    );
    assert!(error(&animated, 1, 1).contains("animated"));
}

#[test]
fn scene_png_nodes_are_budgeted_and_refusals_are_keyed() {
    let photo = std::fs::read("fixtures/image-egret-320x213.png").expect("fixture");
    let text = base64_encode(&photo);
    assert!(text.len() <= MAX_PNG_BASE64);

    let mut scene = InteractiveScene::new();
    let mut nodes = vec![
        json!({"key":"bg","kind":"rect","bounds":[0,0,400,300],"color":[0,0,0,1]}),
        node("photo", &photo, 320, 213),
        node("again", &photo, 320, 213),
    ];
    validate_nodes(&nodes).expect("valid");
    scene.apply(&nodes).expect("apply");
    nodes[0]["color"] = json!([0.1, 0.1, 0.1, 1]);
    scene.apply(&nodes).expect("patch");
    validate_nodes(&nodes).expect("revalidate");
    assert!(
        decode_cached(&text, 320, 214).is_err(),
        "cached dims still checked"
    );

    let mut corrupt = photo.clone();
    let idat = chunk(&corrupt, b"IDAT");
    corrupt[idat + 20] ^= 0xFF;
    let refused = |nodes: &[Value]| format!("{:#}", validate_nodes(nodes).expect_err("refused"));
    let reason = refused(&[
        node("photo", &photo, 320, 213),
        node("broken", &corrupt, 320, 213),
    ]);
    assert!(reason.starts_with("image node broken:"), "{reason}");
    assert!(scene.apply(&[node("broken", &corrupt, 320, 213)]).is_err());
    assert!(
        !scene.apply(&nodes).expect("reapply"),
        "a refused scene leaves the previous nodes in place"
    );

    assert!(
        refused(&[node("tall", &solid(1, 1025, [1; 3]), 1, 1025)]).starts_with("image node tall:")
    );
    assert!(refused(&[node("lie", &photo, 320, 212)]).contains("declares 320x212"));
    let huge = "A".repeat(MAX_PNG_BASE64 + 4);
    let reason = refused(&[json!({"key":"long","kind":"image","bounds":[0,0,1,1],
        "image":{"width":1,"height":1,"png":huge}})]);
    assert!(
        reason.starts_with("image node long:") && reason.contains("limit"),
        "{reason}"
    );
    let both = json!({"key":"both","kind":"image","bounds":[0,0,1,1],
        "image":{"width":1,"height":1,"png":base64_encode(&solid(1, 1, [0; 3])),"rgba":[0,0,0,255]}});
    assert!(refused(&[both]).contains("exactly one"));

    // Two distinct 1024x1024 PNGs fill the 8 MiB budget; a third distinct one is refused
    // before decoding, while reusing one does not count twice and raw RGBA stays separate.
    let full: Vec<Vec<u8>> = (0..3).map(|i| solid(1024, 1024, [i, 0, 0])).collect();
    let fits = vec![
        node("a", &full[0], 1024, 1024),
        node("b", &full[1], 1024, 1024),
        node("a2", &full[0], 1024, 1024),
        json!({"key":"raw","kind":"image","bounds":[0,0,1,1],"image":{"width":256,"height":256,"rgba":vec![0;256*256*4]}}),
    ];
    validate_nodes(&fits).expect("8 MiB of distinct PNG plus raw RGBA");
    let mut over = fits.clone();
    over.push(node("c", &full[2], 1024, 1024));
    let reason = refused(&over);
    assert!(
        reason.starts_with("image node c:") && reason.contains("budget"),
        "{reason}"
    );
}

#[test]
fn crops_fit_their_byte_cap_for_seeded_noise() {
    let (width, height) = (1280u32, 720u32);
    let pixels = seeded_noise((width * height * 4) as usize, 42)
        .chunks(4)
        .flat_map(|p| [p[0], p[1], p[2], 255])
        .collect::<Vec<u8>>();
    let crop = crop_png(&pixels, (width, height), [0, 0, width, height]).expect("crop");
    assert!(crop.png.len() <= MAX_CROP_PNG, "{}", crop.png.len());
    assert!(crop.divisor >= 4);
    assert_eq!(
        (crop.width, crop.height),
        (width.div_ceil(crop.divisor), height.div_ceil(crop.divisor))
    );
    let decoded = decode_png_rgba(&crop.png, crop.width, crop.height).expect("decodes");
    assert_eq!(decoded.len(), (crop.width * crop.height * 4) as usize);

    let small = crop_png(&pixels, (width, height), [10, 20, 30, 40]).expect("crop");
    assert_eq!((small.width, small.height, small.divisor), (30, 40, 1));
    let exact = decode_png_rgba(&small.png, 30, 40).expect("decodes");
    let at = |x: usize, y: usize| &pixels[(y * width as usize + x) * 4..][..4];
    assert_eq!(
        &exact[..4],
        at(10, 20),
        "divisor 1 copies the frame exactly"
    );
    assert!(crop_png(&pixels, (width, height), [1270, 0, 20, 10]).is_err());
}
