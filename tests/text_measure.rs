use hearth::text::{Font, Overflow, measure};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

struct Counting;
thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) }
    }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn letter_spacing_adds_pixels_per_glyph() {
    let width = |letter_spacing| {
        let font = Font {
            letter_spacing,
            ..Font::default()
        };
        measure("WORKSPACE", 16.0, font, Overflow::Clip, None)[0]
    };
    let plain = width(0.0);
    assert!((width(4.0) - plain - 9.0 * 4.0).abs() <= 1.0);
    assert!((plain - width(-1.0) - 9.0).abs() <= 1.0);
    assert_eq!(width(0.0), plain, "spacing is part of the cache key");
}

#[test]
fn measure_cache_hits_do_not_allocate() {
    let cases = [
        ("a peer on the tailnet", Overflow::Ellipsis, None),
        ("a peer on the tailnet", Overflow::Clip, None),
        (
            "wrapped text that needs more room",
            Overflow::Wrap,
            Some(80.0),
        ),
    ];
    let first: Vec<_> = cases
        .iter()
        .map(|(text, overflow, width)| measure(text, 16.0, Font::default(), *overflow, *width))
        .collect();
    let before = ALLOCATIONS.with(Cell::get);
    for _ in 0..100 {
        for ((text, overflow, width), expected) in cases.iter().zip(&first) {
            assert_eq!(
                measure(text, 16.0, Font::default(), *overflow, *width),
                *expected
            );
        }
    }
    assert_eq!(
        ALLOCATIONS.with(Cell::get),
        before,
        "a cached measurement must not allocate"
    );
    let wider = measure(
        cases[2].0,
        16.0,
        Font::default(),
        Overflow::Wrap,
        Some(400.0),
    );
    assert!(wider[1] < first[2][1], "width is part of the cache key");
}
