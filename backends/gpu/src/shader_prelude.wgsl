// Prelude prepended to custom WGSL fragment shaders registered via `Host::set_shader`.
// User shaders must define:
//   fn shader_main(in: ShaderInput) -> vec4f
// returning premultiplied RGBA. Rounded corners (`radius`), ancestor `round_clip`, `mask`,
// rectangular `clip`, and layer `opacity` are applied automatically by `_jsnir_fragment`.

struct ShaderUniforms {
    // Logical quad size `(width, height)`, device scale, and elapsed seconds.
    size: vec2f,
    scale: f32,
    time: f32,
    // Pointer in quad-local logical pixels: `xy` = pos, `z` = 1 if present, `w` = 1 if inside.
    pointer: vec4f,
    // Up to 8 user float parameters (`params[0..4]` and `params[4..8]`).
    params0: vec4f,
    params1: vec4f,
    // Up to 4 user colors in straight RGBA `[0, 1]`.
    color0: vec4f,
    color1: vec4f,
    color2: vec4f,
    color3: vec4f,
    // Pixel dimensions of `shader_tex`, or `(0, 0)` when no texture is bound.
    tex_size: vec2f,
    _pad: vec2f,
}

struct _JsnirGeom {
    edges: vec4f,
    tex_uv: vec4f,
    shape_px: vec4f,
    radii: vec4f,
    round_clip: vec4f,
    clip_radii: vec4f,
    mask_rect: vec4f,
}

struct ShaderInput {
    // Normalized quad coordinates in `[0, 1]`, top-left `(0, 0)` to bottom-right `(1, 1)`.
    uv: vec2f,
    // Logical pixels relative to quad top-left (`uv * u.size`).
    pos: vec2f,
    // Device pixels relative to quad top-left (`uv * u.size * u.scale`).
    pixel: vec2f,
    // Device pixels in the current render target (`@builtin(position).xy`).
    screen_pos: vec2f,
}

struct _JsnirVertex {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
}

@group(0) @binding(0) var shader_tex: texture_2d<f32>;
@group(0) @binding(1) var shader_sampler: sampler;
@group(1) @binding(0) var _jsnir_mask: texture_2d<f32>;
@group(1) @binding(1) var _jsnir_mask_sampler: sampler;
@group(2) @binding(0) var<uniform> u: ShaderUniforms;
@group(2) @binding(1) var<uniform> _jsnir: _JsnirGeom;

// Samples `shader_tex` at level 0 across its UV sub-rectangle (safe inside non-uniform branches).
fn sample_tex(uv: vec2f) -> vec4f {
    let mapped = mix(_jsnir.tex_uv.xy, _jsnir.tex_uv.zw, clamp(uv, vec2f(0.0), vec2f(1.0)));
    return textureSampleLevel(shader_tex, shader_sampler, mapped, 0.0);
}

@vertex fn _jsnir_vertex(@builtin(vertex_index) index: u32) -> _JsnirVertex {
    let uv = vec2f(f32(index & 1u), f32(index >> 1u));
    return _JsnirVertex(
        vec4f(mix(_jsnir.edges.xy, _jsnir.edges.zw, uv), 0.0, 1.0),
        uv,
    );
}

fn _jsnir_rounded(p: vec2f, origin: vec2f, size: vec2f, radii: vec4f) -> f32 {
    let half_size = size * 0.5;
    let local = p - origin - half_size;
    let corner = select(
        select(radii.x, radii.w, local.y > 0.0),
        select(radii.y, radii.z, local.y > 0.0),
        local.x > 0.0,
    );
    let r = clamp(corner, 0.0, min(half_size.x, half_size.y));
    let offset = abs(local) - (half_size - r);
    return length(max(offset, vec2f(0.0))) + min(max(offset.x, offset.y), 0.0) - r;
}

fn _jsnir_coverage(distance: f32) -> f32 {
    return clamp(0.5 - distance, 0.0, 1.0);
}

@fragment fn _jsnir_fragment(v: _JsnirVertex) -> @location(0) vec4f {
    let size_px = _jsnir.shape_px.xy;
    let p = v.uv * size_px;
    let mask_uv = (p - _jsnir.mask_rect.xy) / _jsnir.mask_rect.zw;
    let in_mask = all(mask_uv >= vec2f(0.0)) && all(mask_uv <= vec2f(1.0));
    let mask_alpha = select(0.0, textureSampleLevel(_jsnir_mask, _jsnir_mask_sampler, mask_uv, 0.0).a, in_mask);
    let edge = select(1.0, _jsnir_coverage(_jsnir_rounded(p, vec2f(0.0), size_px, _jsnir.radii)), any(_jsnir.radii > vec4f(0.0)));
    let clip = select(
        1.0,
        _jsnir_coverage(_jsnir_rounded(v.position.xy, _jsnir.round_clip.xy, _jsnir.round_clip.zw, _jsnir.clip_radii)),
        any(_jsnir.clip_radii > vec4f(0.0)),
    );
    let input = ShaderInput(v.uv, v.uv * u.size, p, v.position.xy);
    return shader_main(input) * (edge * mask_alpha * clip);
}
