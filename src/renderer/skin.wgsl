@group(0) @binding(0) var atlas: texture_2d<f32>;
@group(0) @binding(1) var atlas_sampler: sampler;

struct Vertex {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) flags: vec4<f32>,
    @location(2) @interpolate(flat) eyes: vec4<f32>,
}

@vertex
fn vs_main(@location(0) position: vec3<f32>, @location(1) uv: vec2<f32>,
           @location(2) flags: vec4<f32>, @location(3) eyes: vec4<f32>) -> Vertex {
    return Vertex(vec4<f32>(position, 1.0), uv, flags, eyes);
}

fn skin_uv(input: Vertex) -> vec2<f32> {
    let dimensions = vec2<f32>(textureDimensions(atlas));
    let logical_size = vec2<f32>(64.0, 64.0 * dimensions.y / dimensions.x);
    let p = input.uv * logical_size;
    let eye = input.eyes;
    let inside = (p.x >= eye.x && p.x < eye.x + 2.0) ||
                 (p.x >= eye.y && p.x < eye.y + 2.0);
    if inside && p.y >= eye.z && p.y < eye.z + eye.w * input.flags.w {
        return vec2<f32>(input.uv.x, (eye.z + eye.w + 0.5) / logical_size.y);
    }
    return input.uv;
}

fn shade(input: Vertex, texel: vec4<f32>, alpha: f32) -> vec4<f32> {
    var color = clamp(texel.rgb * input.flags.x, vec3<f32>(0.0), vec3<f32>(1.0));
    // The sRGB atlas is sampled in linear light, only UNORM targets need explicit encoding
    if input.flags.z < 0.0 {
        color = select(12.92 * color, 1.055 * pow(color, vec3<f32>(1.0 / 2.4)) - 0.055,
                       color > vec3<f32>(0.0031308));
    }
    return vec4<f32>(color, alpha * abs(input.flags.z));
}

@fragment
fn fs_solid(input: Vertex) -> @location(0) vec4<f32> {
    let texel = textureSampleLevel(atlas, atlas_sampler, skin_uv(input), 0.0);
    if input.flags.y > 0.5 && texel.a < 1.0 { discard; }
    return shade(input, texel, 1.0);
}

@fragment
fn fs_translucent(input: Vertex) -> @location(0) vec4<f32> {
    if input.flags.y < 0.5 { discard; }
    let texel = textureSampleLevel(atlas, atlas_sampler, input.uv, 0.0);
    if texel.a <= 0.0 || texel.a >= 1.0 { discard; }
    return shade(input, texel, texel.a);
}
