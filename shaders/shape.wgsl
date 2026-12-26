// Antialiased rounded rectangles (with border and gradient) and variable-width cubics.
struct View {
    size: vec4<f32>,
}
struct Shape {
    // rect: x, y, width, height. curve: p0, p1.
    a: vec4<f32>,
    // curve: p2, p3.
    b: vec4<f32>,
    // kind, corner radius, border width, stop count
    params: vec4<f32>,
    color: vec4<f32>,
    border: vec4<f32>,
    // rect: gradient direction, whether it is radial. curve: start and end widths in zw.
    dir: vec4<f32>,
    positions: array<vec4<f32>, 2>,
    stops: array<vec4<f32>, 8>,
}

@group(0) @binding(0) var<uniform> view: View;
@group(0) @binding(1) var<storage, read> shapes: array<Shape>;

const SEGMENTS: u32 = 24u;

struct Out {
    @builtin(position) position: vec4<f32>,
    // rect: offset from centre. curve: signed distance from the spine in x, half width in y.
    @location(0) local: vec2<f32>,
    @location(1) @interpolate(flat) instance: u32,
}

fn ndc(pixel: vec2<f32>) -> vec4<f32> {
    return vec4(pixel.x / view.size.x * 2.0 - 1.0, 1.0 - pixel.y / view.size.y * 2.0, 0.0, 1.0);
}

@vertex
fn vertex(@builtin(vertex_index) index: u32, @builtin(instance_index) instance: u32) -> Out {
    let shape = shapes[instance];
    var out: Out;
    out.instance = instance;
    if shape.params.x < 0.5 {
        // Vertices past the quad collapse onto its last corner.
        let v = min(index, 3u);
        let corner = vec2(f32(v & 1u), f32(v >> 1u)) * 2.0 - 1.0;
        let half_size = shape.a.zw * 0.5;
        let local = corner * (half_size + vec2(1.0));
        out.position = ndc(shape.a.xy + half_size + local);
        out.local = local;
        return out;
    }
    let p0 = shape.a.xy;
    let p1 = shape.a.zw;
    let p2 = shape.b.xy;
    let p3 = shape.b.zw;
    let t = f32(index / 2u) / f32(SEGMENTS);
    let u = 1.0 - t;
    let point = p0 * u * u * u + p1 * 3.0 * u * u * t + p2 * 3.0 * u * t * t + p3 * t * t * t;
    var tangent = (p1 - p0) * u * u + (p2 - p1) * 2.0 * u * t + (p3 - p2) * t * t;
    if dot(tangent, tangent) < 0.000001 {
        tangent = p3 - p0;
    }
    if dot(tangent, tangent) < 0.000001 {
        tangent = vec2(1.0, 0.0);
    }
    let along = normalize(tangent);
    let half_width = mix(shape.dir.z, shape.dir.w, t) * 0.5;
    let side = f32(index & 1u) * 2.0 - 1.0;
    let reach = half_width + 1.0;
    out.position = ndc(point + vec2(-along.y, along.x) * side * reach);
    out.local = vec2(side * reach, half_width);
    return out;
}

fn encode(c: vec3<f32>) -> vec3<f32> {
    return select(1.055 * pow(c, vec3(1.0 / 2.4)) - 0.055, c * 12.92, c <= vec3(0.0031308));
}
fn decode(c: vec3<f32>) -> vec3<f32> {
    return select(pow((c + 0.055) / 1.055, vec3(2.4)), c / 12.92, c <= vec3(0.04045));
}

fn stop_at(shape_index: u32, i: u32) -> f32 {
    return shapes[shape_index].positions[i / 4u][i % 4u];
}

// Stops blend in sRGB, as the toolkit the art was designed against does.
fn gradient(shape_index: u32, t: f32) -> vec4<f32> {
    let count = u32(shapes[shape_index].params.w);
    let radial = shapes[shape_index].dir.z > 0.5;
    var colour = shapes[shape_index].stops[0];
    var at = stop_at(shape_index, 0u);
    for (var i = 1u; i < count; i++) {
        let next = shapes[shape_index].stops[i];
        let end = stop_at(shape_index, i);
        if t <= at {
            return colour;
        }
        if t < end {
            let linear = (t - at) / max(end - at, 0.000001);
            // A kink at a stop reads as a ring in a glow.
            let k = select(linear, linear * linear * (3.0 - 2.0 * linear), radial);
            let mixed = mix(encode(colour.rgb), encode(next.rgb), k);
            return vec4(decode(mixed), mix(colour.a, next.a, k));
        }
        colour = next;
        at = end;
    }
    return colour;
}

// Spreads the rounding of an 8-bit sRGB target over neighbouring pixels.
fn dither(premultiplied: vec4<f32>, pixel: vec2<f32>) -> vec4<f32> {
    if premultiplied.a <= 0.0 {
        return premultiplied;
    }
    let noise = (fract(52.9829189 * fract(dot(pixel, vec2(0.06711056, 0.00583715)))) - 0.5) / 255.0;
    let alpha = clamp(premultiplied.a + noise, 0.0, 1.0);
    let colour = decode(max(encode(premultiplied.rgb) + noise, vec3(0.0)));
    return vec4(min(colour, vec3(1.0)), alpha);
}

@fragment
fn fragment(in: Out) -> @location(0) vec4<f32> {
    let shape = shapes[in.instance];
    if shape.params.x > 0.5 {
        let cover = clamp(in.local.y + 0.5 - abs(in.local.x), 0.0, 1.0);
        let alpha = cover * shape.color.a;
        return vec4(shape.color.rgb * alpha, alpha);
    }
    let half_size = shape.a.zw * 0.5;
    let radius = shape.params.y;
    let q = abs(in.local) - half_size + vec2(radius);
    let distance = length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - radius;
    let cover = clamp(0.5 - distance, 0.0, 1.0);
    var fill = shape.color;
    let radial = shape.params.w > 0.5 && shape.dir.z > 0.5;
    if shape.params.w > 0.5 {
        let extent = max(abs(shape.dir.x) * shape.a.z + abs(shape.dir.y) * shape.a.w, 0.000001);
        var at = dot(in.local, shape.dir.xy) / extent + 0.5;
        if radial {
            at = length(in.local / max(half_size, vec2(0.000001)));
        }
        fill = gradient(in.instance, at) * shape.color;
    }
    var colour = vec4(fill.rgb * fill.a, fill.a);
    if radial {
        colour = dither(colour, in.position.xy);
    }
    let width = shape.params.z;
    if width > 0.0 {
        let inside = clamp(distance + width + 0.5, 0.0, 1.0);
        let border = vec4(shape.border.rgb * shape.border.a, shape.border.a) * inside;
        colour = border + colour * (1.0 - border.a);
    }
    return colour * cover;
}
