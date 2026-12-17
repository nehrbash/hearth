use hearth::gpu::Gpu;
use hearth::interactive::InteractiveScene;
use hearth::render;
use serde_json::{Value, json};

const SIZE: [u32; 2] = [360, 300];

fn panel(rows: usize) -> Vec<Value> {
    let fill = |key: &str, parent: &str, color: [f32; 4]| {
        json!({"key":key,"kind":"rect","parent":parent,"order":-1,"color":color,
               "layout":{"position":"absolute","left":0,"top":0,"right":0,"bottom":0}})
    };
    let mut nodes = vec![
        json!({"key":"panel","kind":"group","bounds":[0,0,SIZE[0],SIZE[1]],
               "layout":{"padding":12,"gap":8}}),
        fill("panel-bg", "panel", [0.1, 0.11, 0.14, 1.0]),
        json!({"key":"title","kind":"text","parent":"panel","text":"Peers","font_size":18,
               "color":[1,1,1,1],"layout":{}}),
        json!({"key":"list","kind":"group","parent":"panel",
               "layout":{"overflow":"scroll","grow":1,"gap":4}}),
    ];
    for i in 0..rows {
        let row = format!("row-{i}");
        let shade = if i % 2 == 0 { 0.22 } else { 0.18 };
        nodes.push(
            json!({"key":row,"kind":"group","parent":"list","input":true,
            "layout":{"direction":"row","align":"center","height":36,"padding":[0,12,0,12]}}),
        );
        nodes.push(fill(
            &format!("{row}-bg"),
            &row,
            [shade, shade, shade + 0.04, 1.0],
        ));
        nodes.push(
            json!({"key":format!("{row}-text"),"kind":"text","parent":row,
            "text":format!("host-{i}.example.net"),"font_size":14,"color":[1,1,1,1],
            "layout":{}}),
        );
    }
    nodes
}

#[test]
fn scrolled_list_clips_to_its_container_and_renders() -> anyhow::Result<()> {
    let mut scene = InteractiveScene::new();
    scene.apply(&panel(14))?;
    assert_eq!(scene.input_at(100.0, 280.0).as_deref(), Some("row-5"));
    assert!(scene.scroll(100.0, 100.0, 150.0));
    assert_eq!(scene.input_at(100.0, 280.0).as_deref(), Some("row-9"));
    // row-3 now spans y 12..48 unclipped, under the title and above the list's top edge.
    assert_eq!(
        scene.input_at(100.0, 20.0),
        None,
        "rows scrolled above the container are not hittable over the title"
    );
    let Ok(path) = std::env::var("HEARTH_SCROLL_PNG") else {
        return Ok(());
    };
    let gpu = pollster::block_on(Gpu::request(&Gpu::instance(), None))?;
    let pixels = render::offscreen(&gpu, &scene.scene()?, SIZE[0], SIZE[1])?;
    let mut encoder = png::Encoder::new(std::fs::File::create(path)?, SIZE[0], SIZE[1]);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header()?.write_image_data(&pixels)?;
    Ok(())
}
