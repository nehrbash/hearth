// `art`, premultiplied, moved towards the tone's hues at its own luminance: shade in the
// darks, light in the highlights.
fn toned(art: vec4<f32>) -> vec4<f32> {
    let strength = uniforms.tone_shade.w;
    if strength <= 0.0 || art.a <= 0.0 { return art; }
    let weights = vec3(0.2126, 0.7152, 0.0722);
    let color = art.rgb / art.a;
    let luminance = dot(color, weights);
    let hue = mix(uniforms.tone_shade.rgb / max(dot(uniforms.tone_shade.rgb, weights), 1e-4),
        uniforms.tone_light.rgb / max(dot(uniforms.tone_light.rgb, weights), 1e-4),
        smoothstep(0.03, 0.35, luminance));
    let clipped = min(luminance * hue, vec3(1.0));
    // White makes up the luminance a clipped channel lost.
    let lost = luminance - dot(clipped, weights);
    let target_color = clipped + (1.0 - clipped) * max(lost, 0.0) / max(1.0 - luminance + lost, 1e-4);
    return vec4(mix(color, target_color, strength) * art.a, art.a);
}

@fragment
fn fragment(in: VertexOut) -> @location(0) vec4<f32> {
    let local = (in.uv * uniforms.viewport.xy - uniforms.parameters.xy) / uniforms.parameters.zw;
    if any(local < vec2(0.0)) || any(local > vec2(1.0)) { discard; }
    let ratio = uniforms.crop.zw / uniforms.parameters.zw;
    let maximum = max(0.0, floor(log2(min(uniforms.crop.z, uniforms.crop.w))) - 1.0);
    let level = clamp(log2(max(ratio.x, ratio.y)), 0.0, maximum);
    let footprint = select(exp2(ceil(level)), 0.5, level <= 0.0);
    let inset = min(vec2(footprint), uniforms.crop.zw * 0.5);
    let pixel = clamp(uniforms.crop.xy + local * uniforms.crop.zw,
        uniforms.crop.xy + inset, uniforms.crop.xy + uniforms.crop.zw - inset);
    let uv = pixel / vec2<f32>(textureDimensions(source));
    return toned(textureSampleLevel(source, source_sampler, uv, level)) * uniforms.viewport.z;
}
