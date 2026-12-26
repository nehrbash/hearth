// One surface: a screen frame and rounded rectangles joined by circular fillets.
// Distances are pairs: x shapes the surface, y (true distance) shapes the shadow.
struct Round {
    // centre and half size
    extent: vec4<f32>,
    radius: vec4<f32>,
}
struct Blob {
    // target width and height, smoothing, rect count
    view: vec4<f32>,
    outer: vec4<f32>,
    inner: vec4<f32>,
    // frame radius, whether there is a frame, shadow size
    params: vec4<f32>,
    color: vec4<f32>,
    shadow: vec4<f32>,
    rects: array<Round, 32>,
}

@group(0) @binding(0) var<uniform> blob: Blob;

struct Out {
    @builtin(position) position: vec4<f32>,
    @location(0) pixel: vec2<f32>,
}

@vertex
fn vertex(@builtin(vertex_index) index: u32) -> Out {
    let corner = vec2(f32(index & 1u), f32(index >> 1u)) * 2.0 - 1.0;
    let pixel = blob.outer.xy + corner * blob.outer.zw;
    var out: Out;
    out.position = vec4(
        pixel.x / blob.view.x * 2.0 - 1.0,
        1.0 - pixel.y / blob.view.y * 2.0,
        0.0,
        1.0,
    );
    out.pixel = pixel;
    return out;
}

fn round_box(p: vec2<f32>, extent: vec4<f32>, radius: f32) -> f32 {
    let d = abs(p - extent.xy) - extent.zw + vec2(radius);
    return length(max(d, vec2(0.0))) + min(max(d.x, d.y), 0.0) - radius;
}

// Circular smooth minimum: the fillet is an arc of radius k tangent to both surfaces.
fn smin(a: vec2<f32>, b: vec2<f32>, k: f32) -> vec2<f32> {
    let p = max(vec2(k) - a, vec2(0.0));
    let q = max(vec2(k) - b, vec2(0.0));
    return max(vec2(k), min(a, b)) - sqrt(p * p + q * q);
}

// Circular smooth maximum that keeps a's edge sharp, so the frame reaches the screen edge.
fn smax_sharp(a: f32, b: f32, k: f32) -> f32 {
    let hard = max(a, b);
    let soft = min(-k, hard) + length(max(vec2(a, b) + vec2(k), vec2(0.0)));
    return hard + (soft - hard) * smoothstep(0.0, k * 0.5, -a);
}

// Narrows the blend toward a nearby border without shrinking the fillet radius.
fn border_boost(p: vec2<f32>, extent: vec4<f32>, k: f32) -> f32 {
    let inner_low = blob.inner.xy - blob.inner.zw;
    let inner_high = blob.inner.xy + blob.inner.zw;
    let past_low = smoothstep(vec2(0.0), vec2(k), extent.xy + extent.zw - inner_low);
    let past_high = smoothstep(vec2(0.0), vec2(k), inner_high - (extent.xy - extent.zw));
    let proximity = vec2(1.0) - min(past_low, past_high);
    let q = abs(p - extent.xy) - extent.zw;
    let beyond = max(q, vec2(0.0));
    let corner = length(beyond);
    let face_y = smoothstep(-4.0, 4.0, q.y - q.x);
    let weight = mix(
        vec2(1.0 - face_y, face_y),
        beyond / max(corner, 0.001),
        smoothstep(0.0, 2.0, corner),
    );
    return 1.0 + dot(proximity, weight) * 3.0;
}

// How far the inner wall recedes for a rect pushed into the border.
fn border_sink(p: vec2<f32>, extent: vec4<f32>, k: f32) -> f32 {
    let inner_low = blob.inner.xy - blob.inner.zw;
    let inner_high = blob.inner.xy + blob.inner.zw;
    let thick_low = max(inner_low - (blob.outer.xy - blob.outer.zw), vec2(0.0));
    let thick_high = max(blob.outer.xy + blob.outer.zw - inner_high, vec2(0.0));
    // Half the distance over which the circular blend closes a gap; less dents the wall
    // beside the rect, more lets the rect nestle too deep before the wall yields.
    let onset = k * (2.0 - sqrt(2.0)) * 0.5;
    let low = clamp(inner_low - (extent.xy + extent.zw) - onset, vec2(0.0), thick_low);
    let high = clamp(extent.xy - extent.zw - inner_high - onset, vec2(0.0), thick_high);
    let lateral = max(abs(p - extent.xy) - extent.zw, vec2(0.0));
    let along = vec2(1.0) - smoothstep(vec2(0.0), vec2(k * 2.0), lateral.yx);
    let low_zone = vec2(1.0) - smoothstep(inner_low, inner_low + vec2(k), p);
    let high_zone = smoothstep(inner_high - vec2(k), inner_high, p);
    let sink = max(low * low_zone, high * high_zone) * along;
    return max(sink.x, sink.y);
}

@fragment
fn fragment(in: Out) -> @location(0) vec4<f32> {
    let p = in.pixel;
    let k = blob.view.z;
    let count = min(u32(blob.view.w), 32u);
    let framed = blob.params.y > 0.5;

    var merged = vec2(1e6);
    var sink = 0.0;
    // Only parts nearer than k can blend; the rest take part in the hard minimum.
    var blending: array<vec2<f32>, 32>;
    var found = 0u;
    for (var i = 0u; i < count; i++) {
        let extent = blob.rects[i].extent;
        let distance = round_box(p, extent, blob.rects[i].radius.x);
        var pair = vec2(distance);
        if framed {
            pair.x *= border_boost(p, extent, k);
            sink = max(sink, border_sink(p, extent, k));
        }
        merged = min(merged, pair);
        if distance < k {
            blending[found] = pair;
            found += 1u;
        }
    }
    for (var i = 0u; i < found; i++) {
        for (var j = i + 1u; j < found; j++) {
            merged = min(merged, smin(blending[i], blending[j], k));
        }
    }
    if framed {
        let q = abs(p - blob.outer.xy) - blob.outer.zw;
        let outside = length(max(q, vec2(0.0))) + min(max(q.x, q.y), 0.0) - 1.0;
        let inside = round_box(p, blob.inner, blob.params.x) - sink;
        // A fillet wider than the border would bulge the inner corners.
        let low = blob.inner.xy - blob.inner.zw - (blob.outer.xy - blob.outer.zw);
        let high = blob.outer.xy + blob.outer.zw - (blob.inner.xy + blob.inner.zw);
        let thinnest = min(min(low.x, low.y), min(high.x, high.y));
        let frame = smax_sharp(outside, -inside, max(min(k, thinnest - 1.0), 1.0));
        merged = smin(merged, vec2(frame), k);
    }

    let edge = max(fwidth(merged.x), 0.0001);
    let cover = 1.0 - smoothstep(-edge, edge, merged.x);
    let fill = vec4(blob.color.rgb, 1.0) * (blob.color.a * cover);
    let fade = 1.0 - clamp(merged.y / max(blob.params.z, 0.0001), 0.0, 1.0);
    let shade = blob.shadow.a * fade * fade * (1.0 - cover);
    return fill + vec4(blob.shadow.rgb, 1.0) * shade;
}
