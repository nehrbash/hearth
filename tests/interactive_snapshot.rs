use anyhow::Result;
use hearth::{
    animation::Seconds,
    gpu::Gpu,
    interactive::{InteractiveScene, PointerKind},
    render,
};
use serde_json::{Value, json};
use std::path::Path;
fn toggle() -> Vec<Value> {
    vec![
        json!({"key":"canvas","kind":"rect","bounds":[0,0,400,240],"color":[0.025,0.035,0.06,1]}),
        json!({"key":"title","kind":"text","bounds":[32,28,340,36],"text":"Scheme owns the toggle","font_size":24,"color":[0.92,0.89,0.8,1]}),
        json!({"key":"toggle","kind":"group","bounds":[0,0,336,70],"offset":[32,92],"input":true,"states":{"hover":{"offset":[32,94]},"pressed":{"offset":[32,98]}},"transitions":{"offset":100}}),
        json!({"key":"surface","parent":"toggle","kind":"rect","bounds":[0,0,336,70],"color":[0.12,0.16,0.24,1],"state":"off","states":{"on":{"color":[0.08,0.34,0.26,1]}},"transitions":{"color":200}}),
        json!({"key":"label","parent":"toggle","kind":"text","bounds":[20,20,296,32],"text":"Off · click to enable","font_size":21,"color":[0.95,0.92,0.82,1]}),
        json!({"key":"hint","kind":"text","bounds":[32,190,340,28],"text":"Rust owns hover, press and animation","font_size":16,"color":[0.62,0.69,0.77,1]}),
    ]
}
fn pixels(gpu: &Gpu, scene: &InteractiveScene) -> Result<Vec<u8>> {
    render::offscreen(gpu, &scene.scene()?, 400, 240)
}
fn snapshot(name: &str, pixels: &[u8]) -> Result<()> {
    let path = format!("snapshots/interactive-{name}.png");
    if std::env::var_os("HEARTH_UPDATE_SNAPSHOTS").is_some() {
        render::write_png(Path::new(&path), 400, 240, pixels)?;
    }
    let (width, height, expected) = render::read_png(Path::new(&path))?;
    assert_eq!((width, height), (400, 240));
    assert!(pixels == expected, "Interactive {name} PNG differs");
    Ok(())
}
#[test]
fn toggle_wire_state_and_local_press_produce_distinct_frames() -> Result<()> {
    let gpu = pollster::block_on(Gpu::request(&Gpu::instance(), None))?;
    let mut scene = InteractiveScene::new();
    let mut nodes = toggle();
    scene.apply(&nodes)?;
    let off = pixels(&gpu, &scene)?;
    snapshot("off", &off)?;
    scene.pointer(PointerKind::Press, 100.0, 120.0);
    scene.advance(Seconds::new(0.05)?);
    let pressed = pixels(&gpu, &scene)?;
    snapshot("pressed", &pressed)?;
    assert_ne!(pressed, off);
    assert!(
        scene
            .pointer(PointerKind::Release, 100.0, 120.0)
            .iter()
            .any(|e| e.key == "toggle" && e.event == "activate")
    );
    nodes[3]["state"] = json!("on");
    nodes[4]["text"] = json!("On · click to disable");
    scene.apply(&nodes)?;
    scene.pointer(PointerKind::Leave, 0.0, 0.0);
    scene.advance(Seconds::new(0.1)?);
    let middle = pixels(&gpu, &scene)?;
    snapshot("mid", &middle)?;
    assert!(scene.is_active());
    scene.advance(Seconds::new(0.1)?);
    let on = pixels(&gpu, &scene)?;
    snapshot("on", &on)?;
    assert_ne!(middle, off);
    assert_ne!(middle, on);
    assert_ne!(on, off);
    assert!(!scene.is_active());
    Ok(())
}

#[test]
fn image_pixels_preserve_alpha_group_offsets_and_painter_order() -> Result<()> {
    let gpu = pollster::block_on(Gpu::request(&Gpu::instance(), None))?;
    let image =
        json!({"width":2,"height":2,"rgba":[255,0,0,255,0,255,0,128,0,0,255,255,255,255,255,0]});
    let nodes = vec![
        json!({"key":"background","kind":"rect","bounds":[0,0,400,240],"color":[0.04,0.06,0.1,1]}),
        json!({"key":"title","kind":"text","bounds":[24,16,360,32],"text":"RGBA images from Scheme","font_size":24}),
        json!({"key":"group","kind":"group","offset":[40,64]}),
        json!({"key":"icon","kind":"image","parent":"group","bounds":[0,0,96,96],"image":image}),
        json!({"key":"overlay","kind":"rect","parent":"group","order":1,"bounds":[0,38,96,8],"color":[1,1,0,1]}),
        json!({"key":"copy","kind":"image","bounds":[220,64,96,96],"image":image,"color":[1,1,1,0.5]}),
        json!({"key":"hint","kind":"text","bounds":[24,190,360,32],"text":"Translated, overlaid, and half opacity","font_size":18}),
    ];
    let mut scene = InteractiveScene::new();
    scene.apply(&nodes)?;
    let pixels = pixels(&gpu, &scene)?;
    let pixel = |x: usize, y: usize| &pixels[(y * 400 + x) * 4..(y * 400 + x) * 4 + 4];
    assert_eq!(pixel(45, 69), &[255, 0, 0, 255]);
    assert_eq!(pixel(45, 105), &[255, 255, 0, 255]);
    assert_eq!(pixel(131, 155), pixel(0, 0));
    assert_eq!(pixel(20, 69), pixel(0, 0));
    assert_ne!(pixel(225, 69), pixel(45, 69));
    assert!(pixel(225, 69)[0] > pixel(0, 0)[0]);
    snapshot("image", &pixels)?;
    Ok(())
}

#[test]
fn png_image_nodes_render_the_same_pixels_as_raw_rgba() -> Result<()> {
    let gpu = pollster::block_on(Gpu::request(&Gpu::instance(), None))?;
    let rgba = [
        255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 255, 255, 255, 255, 0,
    ];
    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, 2, 2);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&rgba)?;
    let frame = |image: Value| -> Result<Vec<u8>> {
        let mut scene = InteractiveScene::new();
        scene.apply(&[
            json!({"key":"bg","kind":"rect","bounds":[0,0,400,240],"color":[0.04,0.06,0.1,1]}),
            json!({"key":"icon","kind":"image","bounds":[40,64,96,96],"image":image.clone()}),
            json!({"key":"half","kind":"image","bounds":[220,64,96,96],"image":image,"color":[1,1,1,0.5]}),
        ])?;
        pixels(&gpu, &scene)
    };
    let raw = frame(json!({"width":2,"height":2,"rgba":rgba}))?;
    let encoded =
        frame(json!({"width":2,"height":2,"png":hearth::image_data::base64_encode(&png)}))?;
    assert!(
        raw == encoded,
        "PNG and raw RGBA nodes must render identically"
    );
    Ok(())
}

fn render(gpu: &Gpu, nodes: &[Value], scale: u32) -> Result<Vec<u8>> {
    let mut scene = InteractiveScene::new();
    scene.set_scale(scale);
    scene.apply(nodes)?;
    render::offscreen(gpu, &scene.scene()?, 400 * scale, 240 * scale)
}

#[test]
fn path_nodes_draw_lines_and_arrowheads_clipped_to_their_bounds() -> Result<()> {
    let gpu = pollster::block_on(Gpu::request(&Gpu::instance(), None))?;
    let orange = [1.0, 0.5, 0.0, 1.0];
    let nodes = vec![
        json!({"key":"bg","kind":"rect","bounds":[0,0,400,240],"color":[0.04,0.06,0.1,1]}),
        json!({"key":"swatch","kind":"rect","bounds":[340,200,20,20],"color":orange}),
        json!({"key":"edge","kind":"path","bounds":[20,20,300,120],"color":orange,
            "path":{"commands":[["M",0,40],["L",180,40]],"stroke":{"width":4}}}),
        json!({"key":"arrow","kind":"path","bounds":[20,20,300,120],"color":orange,
            "path":{"commands":[["M",180,30],["L",200,40],["L",180,50],["Z"]],"fill":true}}),
        json!({"key":"escape","kind":"path","bounds":[20,20,300,120],"color":orange,
            "path":{"commands":[["M",0,100],["L",600,100]],"stroke":{"width":4}}}),
        json!({"key":"hollow","kind":"path","bounds":[20,160,100,60],"color":orange,
            "path":{"commands":[["M",10,10],["L",90,10],["L",90,50],["L",10,50],["Z"]],"stroke":{"width":2}}}),
    ];
    for scale in [1u32, 2] {
        let pixels = render(&gpu, &nodes, scale)?;
        let width = (400 * scale) as usize;
        let at = |x: u32, y: u32| {
            let i = (y as usize * scale as usize * width + x as usize * scale as usize) * 4;
            [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
        };
        let (background, filled) = (at(0, 0), at(350, 210));
        assert_ne!(background, filled);
        assert_eq!(at(120, 60), filled, "line body at scale {scale}");
        assert_eq!(at(210, 60), filled, "arrowhead body at scale {scale}");
        assert_eq!(at(217, 60), filled, "arrowhead near the tip");
        assert_eq!(at(214, 53), background, "above the arrowhead's slope");
        assert_eq!(at(214, 67), background, "below the arrowhead's slope");
        assert_eq!(at(223, 60), background, "beyond the tip");
        assert_eq!(at(212, 58), filled, "inside the arrowhead near its slope");
        assert_eq!(at(120, 52), background, "above the line");
        assert_eq!(at(120, 68), background, "below the line");
        assert_eq!(at(100, 120), filled, "escape line inside its bounds");
        assert_eq!(at(318, 120), filled, "escape line up to the right bound");
        assert_eq!(at(322, 120), background, "clipped at the node bounds");
        assert_eq!(at(60, 170), filled, "outline top edge");
        assert_eq!(at(60, 190), background, "outline stays hollow");
    }
    Ok(())
}

#[test]
fn path_fill_uses_the_node_colour_and_state_transitions_recolour_it() -> Result<()> {
    let gpu = pollster::block_on(Gpu::request(&Gpu::instance(), None))?;
    let node = |color: [f32; 4]| {
        vec![
            json!({"key":"bg","kind":"rect","bounds":[0,0,400,240],"color":[0,0,0,1]}),
            json!({"key":"box","kind":"path","bounds":[10,10,50,50],"color":color,
                "path":{"commands":[["M",0,0],["L",50,0],["L",50,50],["L",0,50],["Z"]],"fill":true}}),
            json!({"key":"rect","kind":"rect","bounds":[100,10,50,50],"color":color}),
        ]
    };
    for color in [
        [1.0, 0.0, 0.0, 1.0],
        [0.2, 0.7, 0.4, 1.0],
        [0.0, 0.0, 1.0, 0.5],
    ] {
        let pixels = render(&gpu, &node(color), 1)?;
        let at = |x: usize, y: usize| &pixels[(y * 400 + x) * 4..][..4];
        // The mask and the quad blend a translucent colour through different roundings.
        assert!(
            at(30, 30)
                .iter()
                .zip(at(130, 30))
                .all(|(path, rect)| path.abs_diff(*rect) <= 1),
            "path matches a rect of colour {color:?}"
        );
    }
    Ok(())
}
