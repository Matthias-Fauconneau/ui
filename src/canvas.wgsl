enable wgpu_binding_array;

struct Uniforms {
	viewport_size: vec2<f32>,
	_padding: vec2<f32>,
}

@group(0) @binding(0) var<uniform> uniforms: Uniforms;
@group(0) @binding(1) var linear_sampler: sampler;
@group(0) @binding(2) var coverage_textures: binding_array<texture_2d<f32>, 4096>;
@group(0) @binding(3) var color_textures: binding_array<texture_2d<f32>, 1024>;

struct VertexInput {
	@location(0) rect: vec4<f32>,
	@location(1) uv_rect: vec4<f32>,
	@location(2) clip_rect: vec4<f32>,
	@location(3) color: vec4<f32>,
	@location(4) border_color: vec4<f32>,
	@location(5) params: vec4<f32>,
	@location(6) kind_and_texture: vec2<u32>,
}

struct VertexOutput {
	@builtin(position) position: vec4<f32>,
	@location(0) local_pos: vec2<f32>,
	@location(1) uv: vec2<f32>,
	@location(2) rect_size: vec2<f32>,
	@location(3) clip_rect: vec4<f32>,
	@location(4) color: vec4<f32>,
	@location(5) border_color: vec4<f32>,
	@location(6) params: vec4<f32>,
	@location(7) @interpolate(flat) kind_and_texture: vec2<u32>,
	@location(8) line_start: vec2<f32>,
	@location(9) line_end: vec2<f32>,
}

const KIND_ROUNDED_RECT: u32 = 0u;
const KIND_COVERAGE_GLYPH: u32 = 1u;
const KIND_COLOR_QUAD: u32 = 2u;
const KIND_LINE: u32 = 3u;

@vertex fn vertex(input: VertexInput, @builtin(vertex_index) vertex_index: u32) -> VertexOutput {
	var corners = array<vec2<f32>, 6>(
		vec2<f32>(0.0, 0.0),
		vec2<f32>(1.0, 0.0),
		vec2<f32>(0.0, 1.0),
		vec2<f32>(0.0, 1.0),
		vec2<f32>(1.0, 0.0),
		vec2<f32>(1.0, 1.0),
	);
	let corner = corners[vertex_index];

	var pixel_pos: vec2<f32>;
	var local_pos: vec2<f32>;
	var rect_size: vec2<f32>;
	var line_start = vec2<f32>(0.0, 0.0);
	var line_end = vec2<f32>(0.0, 0.0);

	if input.kind_and_texture.x == KIND_LINE {
		line_start = input.rect.xy;
		line_end = input.rect.zw;
		let pad = input.params.x + 1.5;
		let box_min = min(line_start, line_end) - vec2<f32>(pad, pad);
		let box_max = max(line_start, line_end) + vec2<f32>(pad, pad);
		rect_size = box_max - box_min;
		pixel_pos = box_min + corner * rect_size;
		local_pos = pixel_pos;
	} else {
		rect_size = input.rect.zw;
		local_pos = corner * rect_size;
		pixel_pos = input.rect.xy + local_pos;
	}

	let ndc = vec2<f32>(
		(pixel_pos.x / uniforms.viewport_size.x) * 2.0 - 1.0,
		1.0 - (pixel_pos.y / uniforms.viewport_size.y) * 2.0,
	);
	let uv = mix(input.uv_rect.xy, input.uv_rect.zw, corner);

	return VertexOutput(
		vec4<f32>(ndc, 0.0, 1.0),
		local_pos,
		uv,
		rect_size,
		input.clip_rect,
		input.color,
		input.border_color,
		input.params,
		input.kind_and_texture,
		line_start,
		line_end,
	);
}

fn sdf_rounded_box(p: vec2<f32>, half_size: vec2<f32>, radius: f32) -> f32 {
	let r = min(radius, min(half_size.x, half_size.y));
	let q = abs(p) - half_size + vec2<f32>(r, r);
	return min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0, 0.0))) - r;
}

fn sdf_segment(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
	let pa = p - a;
	let ba = b - a;
	let denom = max(dot(ba, ba), 1e-6);
	let h = clamp(dot(pa, ba) / denom, 0.0, 1.0);
	return length(pa - ba * h);
}

@fragment fn fragment(input: VertexOutput) -> @location(0) vec4<f32> {
	let screen_pos = input.position.xy;
	if screen_pos.x < input.clip_rect.x || screen_pos.y < input.clip_rect.y
		|| screen_pos.x >= input.clip_rect.z || screen_pos.y >= input.clip_rect.w
	{
		discard;
	}

	let kind = input.kind_and_texture.x;
	if kind == KIND_ROUNDED_RECT {
		let half_size = input.rect_size * 0.5;
		let dist = sdf_rounded_box(input.local_pos - half_size, half_size, input.params.x);
		let outer_alpha = clamp(0.5 - dist, 0.0, 1.0);
		if outer_alpha <= 0.001 {
			discard;
		}
		let border_width = input.params.y;
		var col = input.color;
		if border_width > 0.0 {
			let inner_alpha = clamp(0.5 - (dist + border_width), 0.0, 1.0);
			let fill_premul = vec4<f32>(input.color.rgb * input.color.a, input.color.a);
			let border_premul = vec4<f32>(input.border_color.rgb * input.border_color.a, input.border_color.a);
			let mixed = mix(border_premul, fill_premul, inner_alpha);
			return mixed * outer_alpha;
		}
		let a = col.a * outer_alpha;
		return vec4<f32>(col.rgb * a, a);
	}

	if kind == KIND_COVERAGE_GLYPH {
		let cov = textureSampleLevel(coverage_textures[input.kind_and_texture.y], linear_sampler, input.uv, 0.0).r;
		let a = cov * input.color.a;
		if a <= 0.001 {
			discard;
		}
		return vec4<f32>(input.color.rgb * a, a);
	}

	if kind == KIND_COLOR_QUAD {
		let texel = textureSampleLevel(color_textures[input.kind_and_texture.y], linear_sampler, input.uv, 0.0);
		let out_col = texel * input.color;
		if out_col.a <= 0.001 {
			discard;
		}
		return out_col;
	}

	// KIND_LINE
	let dist = sdf_segment(input.local_pos, input.line_start, input.line_end) - input.params.x;
	let alpha = clamp(0.5 - dist, 0.0, 1.0);
	if alpha <= 0.001 {
		discard;
	}
	let a = input.color.a * alpha;
	return vec4<f32>(input.color.rgb * a, a);
}
