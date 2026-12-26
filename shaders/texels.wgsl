// Textures drawn one texel per pixel: tinted coverage masks, and layers faded as one group.
struct Out {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) tint: vec4<f32>,
    // The pixel the texture's corner sits on.
    @location(1) @interpolate(flat) origin: vec2<i32>,
}

@group(0) @binding(0) var texels: texture_2d<f32>;

@vertex
fn vertex(
    @location(0) position: vec2<f32>,
    @location(1) tint: vec4<f32>,
    @location(2) origin: vec2<i32>,
) -> Out {
    var out: Out;
    out.position = vec4(position, 0.0, 1.0);
    out.tint = tint;
    out.origin = origin;
    return out;
}

fn texel(in: Out) -> vec4<f32> {
    return textureLoad(texels, vec2<i32>(floor(in.position.xy)) - in.origin, 0);
}

@fragment
fn mask(in: Out) -> @location(0) vec4<f32> {
    let alpha = in.tint.a * texel(in).r;
    return vec4(in.tint.rgb * alpha, alpha);
}

@fragment
fn layer(in: Out) -> @location(0) vec4<f32> {
    return texel(in) * in.tint.a;
}
