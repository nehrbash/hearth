// Instanced sprites and edge ribbons of a graph. Colours are straight linear RGBA and
// textures premultiplied linear; output is premultiplied.
struct View {
    size: vec4<f32>,
}
struct Sprite {
    rect: vec4<f32>,
    color: vec4<f32>,
    uv: vec4<f32>,
    // kind, stroke width, opacity, atlas layer
    params: vec4<f32>,
    // angle, circle clip, hires slot, unused
    extra: vec4<f32>,
}
struct Edge {
    ends: vec4<f32>,
    control: vec4<f32>,
    color: vec4<f32>,
}

@group(0) @binding(0) var<uniform> view: View;
@group(0) @binding(1) var<storage, read> sprites: array<Sprite>;
@group(0) @binding(1) var<storage, read> edges: array<Edge>;
@group(0) @binding(2) var samp: sampler;
@group(0) @binding(3) var tiles: texture_2d_array<f32>;
@group(0) @binding(4) var whole: texture_2d<f32>;
@group(0) @binding(5) var hires0: texture_2d<f32>;
@group(0) @binding(6) var hires1: texture_2d<f32>;

fn ndc(pixel: vec2<f32>) -> vec4<f32> {
    return vec4(pixel.x / view.size.x * 2.0 - 1.0, 1.0 - pixel.y / view.size.y * 2.0, 0.0, 1.0);
}

struct SpriteOut {
    @builtin(position) position: vec4<f32>,
    @location(0) local: vec2<f32>,
    @location(1) @interpolate(flat) instance: u32,
}

@vertex
fn sprite_vertex(@builtin(vertex_index) vertex: u32, @builtin(instance_index) instance: u32) -> SpriteOut {
    let sprite = sprites[instance];
    let corner = vec2(f32(vertex & 1u), f32(vertex >> 1u)) * 2.0 - 1.0;
    let local = corner * (sprite.rect.zw + vec2(1.0));
    let c = cos(sprite.extra.x);
    let s = sin(sprite.extra.x);
    var out: SpriteOut;
    out.position = ndc(sprite.rect.xy + vec2(c * local.x - s * local.y, s * local.x + c * local.y));
    out.local = local;
    out.instance = instance;
    return out;
}

@fragment
fn sprite_fragment(in: SpriteOut) -> @location(0) vec4<f32> {
    let dx = dpdx(in.local);
    let dy = dpdy(in.local);
    let sprite = sprites[in.instance];
    let half_size = max(sprite.rect.zw, vec2(0.001));
    let kind = u32(sprite.params.x);
    let opacity = sprite.params.z;
    let radial = length(in.local) - half_size.x;
    let box_cover = clamp(half_size - abs(in.local) + vec2(0.5), vec2(0.0), vec2(1.0));
    let cover = box_cover.x * box_cover.y;
    let unit = clamp(in.local / half_size * 0.5 + 0.5, vec2(0.0), vec2(1.0));
    let uv = mix(sprite.uv.xy, sprite.uv.zw, unit);
    let uv_per_pixel = (sprite.uv.zw - sprite.uv.xy) / (half_size * 2.0);
    let circle = select(1.0, clamp(0.5 - radial, 0.0, 1.0), sprite.extra.y > 0.5);
    switch kind {
        // A whole texture over the quad: the glow and label bitmaps.
        case 0u: {
            let per_pixel = vec2(0.5) / half_size;
            return textureSampleGrad(whole, samp, unit, dx * per_pixel, dy * per_pixel) * cover * opacity;
        }
        case 1u: {
            let alpha = clamp(0.5 - radial, 0.0, 1.0) * sprite.color.a * opacity;
            return vec4(sprite.color.rgb * alpha, alpha);
        }
        case 2u: {
            let texel = textureSampleGrad(tiles, samp, uv, i32(sprite.params.w), dx * uv_per_pixel, dy * uv_per_pixel);
            return texel * cover * circle * opacity;
        }
        case 3u: {
            var texel: vec4<f32>;
            if sprite.extra.z < 0.5 {
                texel = textureSampleGrad(hires0, samp, uv, dx * uv_per_pixel, dy * uv_per_pixel);
            } else {
                texel = textureSampleGrad(hires1, samp, uv, dx * uv_per_pixel, dy * uv_per_pixel);
            }
            return texel * cover * circle * opacity;
        }
        case 4u: {
            let alpha = cover * sprite.color.a * opacity;
            return vec4(sprite.color.rgb * alpha, alpha);
        }
        default: {
            let band = clamp(0.5 - radial, 0.0, 1.0) * clamp(radial + sprite.params.y + 0.5, 0.0, 1.0);
            let alpha = band * sprite.color.a * opacity;
            return vec4(sprite.color.rgb * alpha, alpha);
        }
    }
}

const SEGMENTS: u32 = 16u;

struct EdgeOut {
    @builtin(position) position: vec4<f32>,
    @location(0) distance: f32,
    @location(1) @interpolate(flat) instance: u32,
}

@vertex
fn edge_vertex(@builtin(vertex_index) vertex: u32, @builtin(instance_index) instance: u32) -> EdgeOut {
    let edge = edges[instance];
    let a = edge.ends.xy;
    let b = edge.ends.zw;
    let c = edge.control.xy;
    let t = f32(vertex / 2u) / f32(SEGMENTS);
    let u = 1.0 - t;
    let point = a * u * u + c * 2.0 * u * t + b * t * t;
    var tangent = (c - a) * u + (b - c) * t;
    if dot(tangent, tangent) < 0.000001 {
        tangent = b - a;
    }
    if dot(tangent, tangent) < 0.000001 {
        tangent = vec2(1.0, 0.0);
    }
    let along = normalize(tangent);
    let side = f32(vertex & 1u) * 2.0 - 1.0;
    let reach = edge.control.z * 0.5 + 1.0;
    var out: EdgeOut;
    out.position = ndc(point + vec2(-along.y, along.x) * side * reach);
    out.distance = side * reach;
    out.instance = instance;
    return out;
}

@fragment
fn edge_fragment(in: EdgeOut) -> @location(0) vec4<f32> {
    let edge = edges[in.instance];
    let cover = clamp(edge.control.z * 0.5 + 0.5 - abs(in.distance), 0.0, 1.0);
    let alpha = cover * edge.color.a;
    return vec4(edge.color.rgb * alpha, alpha);
}
