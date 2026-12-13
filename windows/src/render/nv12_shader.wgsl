struct Uniforms {
    // scale.xy fits rotated video into viewport with preserved aspect ratio;
    // rot_mode: 0 = 0deg, 1 = 90deg CW, 2 = 180deg, 3 = 270deg CW
    scale_x: f32,
    scale_y: f32,
    rot_mode: u32,
    _pad: u32,
};

@group(0) @binding(0) var<uniform> u: Uniforms;
@group(0) @binding(1) var tex_y: texture_2d<f32>;
@group(0) @binding(2) var tex_uv: texture_2d<f32>;
@group(0) @binding(3) var y_sampler: sampler;
@group(0) @binding(4) var uv_sampler: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    // Two-triangle full quad
    var positions = array<vec2<f32>, 6>(
        vec2<f32>(-1.0,  1.0),
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0, -1.0),
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 1.0, -1.0),
        vec2<f32>( 1.0,  1.0),
    );
    var uvs = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(1.0, 0.0),
    );

    let p = positions[vid];
    var out: VsOut;
    out.pos = vec4<f32>(p.x * u.scale_x, p.y * u.scale_y, 0.0, 1.0);
    out.uv = uvs[vid];
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    var uv = in.uv;
    if u.rot_mode == 1u {
        // 90 deg clockwise
        uv = vec2<f32>(in.uv.y, 1.0 - in.uv.x);
    } else if u.rot_mode == 2u {
        // 180 deg
        uv = vec2<f32>(1.0 - in.uv.x, 1.0 - in.uv.y);
    } else if u.rot_mode == 3u {
        // 270 deg clockwise
        uv = vec2<f32>(1.0 - in.uv.y, in.uv.x);
    }

    let y_raw = textureSample(tex_y, y_sampler, uv).r;
    let uv_raw = textureSample(tex_uv, uv_sampler, uv).rg;

    // BT.709 limited-range NV12 -> linear/sRGB
    let y = (y_raw - 16.0 / 255.0) * (255.0 / 219.0);
    let cb = (uv_raw.r - 128.0 / 255.0) * (255.0 / 224.0);
    let cr = (uv_raw.g - 128.0 / 255.0) * (255.0 / 224.0);

    let r = y + 1.5748 * cr;
    let g = y - 0.187324 * cb - 0.468124 * cr;
    let b = y + 1.8556 * cb;

    let srgb = clamp(vec3<f32>(r, g, b), vec3<f32>(0.0), vec3<f32>(1.0));
    return vec4<f32>(srgb, 1.0);
}
