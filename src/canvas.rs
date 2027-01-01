//! Unified bindless GPU 2D renderer for coverage glyphs, color emoji, images, rounded rects, and lines.

use {
	crate::{
		Result,
		font::{self, Face, GlyphId},
		text::{self, Attribute, Style, View},
		vulkan::{self, Commands, Context, ImageView},
	},
	image::{Image, rgba8},
	std::{collections::HashMap, sync::Arc},
	vector::{int2, num::Ratio, size},
	vulkano::{
		buffer::{Buffer, BufferContents, BufferCreateInfo, BufferUsage, Subbuffer},
		command_buffer::{CopyBufferToImageInfo, RenderingAttachmentInfo, RenderingInfo},
		descriptor_set::{
			allocator::{StandardDescriptorSetAllocator, StandardDescriptorSetAllocatorCreateInfo},
			DescriptorBufferInfo, DescriptorImageInfo, DescriptorSet, WriteDescriptorSet,
			layout::{
				DescriptorBindingFlags, DescriptorSetLayout, DescriptorSetLayoutBinding,
				DescriptorSetLayoutCreateFlags, DescriptorSetLayoutCreateInfo, DescriptorType,
			},
		},
		format::Format,
		image::{
			Image as GpuImage, ImageCreateInfo, ImageType, ImageUsage,
			sampler::{Filter, Sampler, SamplerCreateInfo},
		},
		memory::allocator::{AllocationCreateInfo, MemoryTypeFilter},
		pipeline::{
			DynamicState, GraphicsPipeline, PipelineBindPoint, PipelineLayout, PipelineShaderStageCreateInfo,
			graphics::{
				GraphicsPipelineCreateInfo,
				color_blend::{AttachmentBlend, BlendFactor, BlendOp, ColorBlendAttachmentState, ColorBlendState},
				input_assembly::{InputAssemblyState, PrimitiveTopology},
				multisample::MultisampleState,
				rasterization::{CullMode, RasterizationState},
				subpass::PipelineRenderingCreateInfo,
				vertex_input::{Vertex, VertexDefinition},
				viewport::Viewport,
			},
			layout::PipelineLayoutCreateInfo,
		},
		render_pass::{AttachmentLoadOp, AttachmentStoreOp},
		shader::{ShaderModule, ShaderModuleCreateInfo, ShaderStages},
	},
};

pub const MAX_COVERAGE_TEXTURES: u32 = 4096;
pub const MAX_COLOR_TEXTURES: u32 = 1024;

pub const KIND_ROUNDED_RECT: u32 = 0;
pub const KIND_COVERAGE_GLYPH: u32 = 1;
pub const KIND_COLOR_QUAD: u32 = 2;
pub const KIND_LINE: u32 = 3;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, BufferContents)]
pub struct CanvasUniforms {
	pub viewport_size: [f32; 2],
	pub _padding: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, BufferContents, Vertex)]
pub struct CanvasInstance {
	#[format(R32G32B32A32_SFLOAT)]
	pub rect: [f32; 4],
	#[format(R32G32B32A32_SFLOAT)]
	pub uv_rect: [f32; 4],
	#[format(R32G32B32A32_SFLOAT)]
	pub clip_rect: [f32; 4],
	#[format(R32G32B32A32_SFLOAT)]
	pub color: [f32; 4],
	#[format(R32G32B32A32_SFLOAT)]
	pub border_color: [f32; 4],
	#[format(R32G32B32A32_SFLOAT)]
	pub params: [f32; 4],
	#[format(R32G32_UINT)]
	pub kind_and_texture: [u32; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct GlyphKey {
	face_id: usize,
	scale_key: u32,
	glyph_id: u16,
}

#[derive(Clone, Copy, Debug)]
enum GlyphEntry {
	Coverage {
		texture_index: u32,
		width: u32,
		height: u32,
		bearing_x: i32,
		top_y: i32,
	},
	Color {
		texture_index: u32,
		width: u32,
		height: u32,
		offset_x: i16,
		offset_y: i16,
		pixels_per_em: u16,
	},
	Empty,
}

enum PendingUpload {
	Coverage {
		slot: u32,
		image: Arc<GpuImage>,
		staging: Subbuffer<[u8]>,
	},
	Color {
		slot: u32,
		image: Arc<GpuImage>,
		staging: Subbuffer<[rgba8]>,
	},
}

fn load_canvas_shader(device: &Arc<vulkano::device::Device>) -> std::result::Result<Arc<ShaderModule>, vulkano::VulkanError> {
	unsafe extern "C" {
		#[link_name = "_binary_canvas_spv_start"]
		static START: [u8; 1];
		#[link_name = "_binary_canvas_spv_end"]
		static END: [u8; 1];
	}
	let len = unsafe { END.as_ptr().offset_from(START.as_ptr()) } as usize;
	let bytes = unsafe { std::slice::from_raw_parts(START.as_ptr(), len) };
	let words = bytemuck::allocation::pod_collect_to_vec::<u8, u32>(bytes);
	unsafe { ShaderModule::new(device, &ShaderModuleCreateInfo::new(&words)) }
}

/// Convert an sRGB byte channel in `0..=255` to linear `0.0..=1.0`.
#[inline]
pub fn srgb_byte_to_linear(value: u8) -> f32 {
	let s = value as f32 / 255.0;
	if s <= 0.04045 {
		s / 12.92
	} else {
		((s + 0.055) / 1.055).powf(2.4)
	}
}

/// Convert straight-alpha sRGB `rgba8` to linear `[r, g, b, a]`.
#[inline]
pub fn rgba8_to_linear(color: rgba8) -> [f32; 4] {
	[
		srgb_byte_to_linear(color.r),
		srgb_byte_to_linear(color.g),
		srgb_byte_to_linear(color.b),
		color.a as f32 / 255.0,
	]
}

/// Unified bindless GPU 2D renderer.
pub struct Canvas {
	pipeline: Arc<GraphicsPipeline>,
	pipeline_layout: Arc<PipelineLayout>,
	descriptor_set: Arc<DescriptorSet>,
	uniform_buffer: Subbuffer<CanvasUniforms>,
	instance_buffers: [Option<Subbuffer<[CanvasInstance]>>; 4],
	instance_capacities: [usize; 4],
	instance_ring_index: usize,
	coverage_views: Vec<Option<Arc<ImageView>>>,
	color_views: Vec<Option<Arc<ImageView>>>,
	next_coverage_slot: u32,
	next_color_slot: u32,
	glyph_cache: HashMap<GlyphKey, GlyphEntry>,
	pending_uploads: Vec<PendingUpload>,
	retired_images: Vec<(u64, Arc<GpuImage>)>,
	frame_index: u64,
	instances: Vec<CanvasInstance>,
}

impl Canvas {
	pub fn new(context: &Context) -> Result<Self> {
		let shader = load_canvas_shader(&context.device)?;
		let vertex_entry = shader.entry_point("vertex").ok_or("missing canvas vertex entry point")?;
		let fragment_entry = shader.entry_point("fragment").ok_or("missing canvas fragment entry point")?;

		let bindless_flags = DescriptorBindingFlags::PARTIALLY_BOUND
			| DescriptorBindingFlags::UPDATE_AFTER_BIND
			| DescriptorBindingFlags::UPDATE_UNUSED_WHILE_PENDING;

		let bindings = [
			DescriptorSetLayoutBinding {
				binding: 0,
				stages: ShaderStages::VERTEX,
				..DescriptorSetLayoutBinding::new(DescriptorType::UniformBuffer)
			},
			DescriptorSetLayoutBinding {
				binding: 1,
				stages: ShaderStages::FRAGMENT,
				..DescriptorSetLayoutBinding::new(DescriptorType::Sampler)
			},
			DescriptorSetLayoutBinding {
				binding: 2,
				descriptor_count: MAX_COVERAGE_TEXTURES,
				stages: ShaderStages::FRAGMENT,
				binding_flags: bindless_flags,
				..DescriptorSetLayoutBinding::new(DescriptorType::SampledImage)
			},
			DescriptorSetLayoutBinding {
				binding: 3,
				descriptor_count: MAX_COLOR_TEXTURES,
				stages: ShaderStages::FRAGMENT,
				binding_flags: bindless_flags,
				..DescriptorSetLayoutBinding::new(DescriptorType::SampledImage)
			},
		];

		let set_layout = DescriptorSetLayout::new(
			&context.device,
			&DescriptorSetLayoutCreateInfo {
				flags: DescriptorSetLayoutCreateFlags::UPDATE_AFTER_BIND_POOL,
				bindings: &bindings,
				..vulkan::default()
			},
		)?;

		let pipeline_layout = PipelineLayout::new(
			&context.device,
			&PipelineLayoutCreateInfo {
				set_layouts: &[&set_layout],
				..vulkan::default()
			},
		)?;

		let vertex_input_state = CanvasInstance::per_instance().definition(&vertex_entry)?;
		let stages = [
			PipelineShaderStageCreateInfo::new(&vertex_entry),
			PipelineShaderStageCreateInfo::new(&fragment_entry),
		];

		let pipeline = GraphicsPipeline::new(
			&context.device,
			None,
			&GraphicsPipelineCreateInfo {
				stages: &stages,
				vertex_input_state: Some(&vertex_input_state),
				input_assembly_state: Some(&InputAssemblyState {
					topology: PrimitiveTopology::TriangleList,
					..vulkan::default()
				}),
				viewport_state: Some(&vulkan::default()),
				rasterization_state: Some(&RasterizationState {
					cull_mode: CullMode::None,
					..vulkan::default()
				}),
				multisample_state: Some(&MultisampleState::default()),
				color_blend_state: Some(&ColorBlendState {
					attachments: &[ColorBlendAttachmentState {
						blend: Some(AttachmentBlend {
							color_blend_op: BlendOp::Add,
							src_color_blend_factor: BlendFactor::One,
							dst_color_blend_factor: BlendFactor::OneMinusSrcAlpha,
							alpha_blend_op: BlendOp::Add,
							src_alpha_blend_factor: BlendFactor::One,
							dst_alpha_blend_factor: BlendFactor::OneMinusSrcAlpha,
						}),
						..vulkan::default()
					}],
					..vulkan::default()
				}),
				dynamic_state: &[DynamicState::Viewport],
				subpass: Some(
					(&PipelineRenderingCreateInfo {
						color_attachment_formats: &[Some(context.format)],
						..vulkan::default()
					})
						.into(),
				),
				..GraphicsPipelineCreateInfo::new(&pipeline_layout)
			},
		)?;

		let uniform_buffer = Buffer::new_sized::<CanvasUniforms>(
			&context.memory_allocator,
			&BufferCreateInfo {
				usage: BufferUsage::UNIFORM_BUFFER,
				..vulkan::default()
			},
			&AllocationCreateInfo {
				memory_type_filter: MemoryTypeFilter::PREFER_HOST | MemoryTypeFilter::HOST_SEQUENTIAL_WRITE,
				..vulkan::default()
			},
		)?;

		let sampler = Sampler::new(
			&context.device,
			&SamplerCreateInfo {
				mag_filter: Filter::Linear,
				min_filter: Filter::Linear,
				..vulkan::default()
			},
		)?;

		let uniform_info = DescriptorBufferInfo {
			buffer: Some(uniform_buffer.buffer()),
			offset: uniform_buffer.offset(),
			range: None,
		};
		let sampler_info = DescriptorImageInfo {
			sampler: Some(&sampler),
			..Default::default()
		};

		let bindless_allocator = Arc::new(StandardDescriptorSetAllocator::new(
			&context.device,
			&StandardDescriptorSetAllocatorCreateInfo {
				set_count: 1,
				update_after_bind: true,
				..Default::default()
			},
		));
		let descriptor_set = DescriptorSet::new(
			&bindless_allocator,
			&set_layout,
			&[
				WriteDescriptorSet::buffer(0, &uniform_info),
				WriteDescriptorSet::image(1, &sampler_info),
			],
			&[],
		)?;

		Ok(Self {
			pipeline,
			pipeline_layout,
			descriptor_set,
			uniform_buffer,
			instance_buffers: [None, None, None, None],
			instance_capacities: [0; 4],
			instance_ring_index: 0,
			coverage_views: Vec::new(),
			color_views: Vec::new(),
			next_coverage_slot: 0,
			next_color_slot: 0,
			glyph_cache: HashMap::new(),
			pending_uploads: Vec::new(),
			retired_images: Vec::new(),
			frame_index: 0,
			instances: Vec::new(),
		})
	}

	/// Start a new frame's 2D draw list.
	pub fn begin_frame(&mut self) {
		self.instances.clear();
		self.frame_index = self.frame_index.wrapping_add(1);
		let current = self.frame_index;
		self.retired_images.retain(|(retired_at, _)| current.saturating_sub(*retired_at) < 4);
	}

	/// Current number of queued instances.
	pub fn instance_count(&self) -> usize {
		self.instances.len()
	}

	/// Push a solid or rounded rectangle with optional border (colors are straight-alpha linear RGBA).
	#[allow(clippy::too_many_arguments)]
	pub fn push_rounded_rect(
		&mut self,
		rect: [f32; 4],
		corner_radius: f32,
		color: [f32; 4],
		border_width: f32,
		border_color: [f32; 4],
		clip_rect: [f32; 4],
	) {
		if rect[2] <= 0.0 || rect[3] <= 0.0 || (color[3] <= 0.0 && border_color[3] <= 0.0) {
			return;
		}
		self.instances.push(CanvasInstance {
			rect,
			uv_rect: [0.0, 0.0, 1.0, 1.0],
			clip_rect,
			color,
			border_color,
			params: [corner_radius, border_width, 0.0, 0.0],
			kind_and_texture: [KIND_ROUNDED_RECT, 0],
		});
	}

	/// Push a solid unbordered rectangle.
	pub fn push_rect(&mut self, rect: [f32; 4], color: [f32; 4], clip_rect: [f32; 4]) {
		self.push_rounded_rect(rect, 0.0, color, 0.0, [0.0; 4], clip_rect);
	}

	/// Push an antialiased SDF capsule line segment from `start` to `end`.
	pub fn push_line(
		&mut self,
		start: [f32; 2],
		end: [f32; 2],
		thickness: f32,
		color: [f32; 4],
		clip_rect: [f32; 4],
	) {
		if thickness <= 0.0 || color[3] <= 0.0 {
			return;
		}
		self.instances.push(CanvasInstance {
			rect: [start[0], start[1], end[0], end[1]],
			uv_rect: [0.0, 0.0, 1.0, 1.0],
			clip_rect,
			color,
			border_color: [0.0; 4],
			params: [thickness * 0.5, 0.0, 0.0, 0.0],
			kind_and_texture: [KIND_LINE, 0],
		});
	}

	/// Allocate a new bindless color texture slot (`R8G8B8A8_SRGB`) and queue upload.
	pub fn register_color_image(&mut self, context: &Context, source: Image<&[rgba8]>) -> Result<u32> {
		let slot = self.next_color_slot;
		if slot >= MAX_COLOR_TEXTURES {
			return Err("color bindless texture array is full".into());
		}
		self.next_color_slot += 1;
		self.upload_color_slot(context, slot, source)?;
		Ok(slot)
	}

	/// Replace an existing bindless color texture slot with new image data (retires old image safely).
	pub fn update_color_image(&mut self, context: &Context, slot: u32, source: Image<&[rgba8]>) -> Result {
		if slot >= MAX_COLOR_TEXTURES {
			return Err("color bindless texture slot out of range".into());
		}
		if let Some(Some(old_view)) = self.color_views.get(slot as usize) {
			self.retired_images.push((self.frame_index, old_view.image().clone()));
		}
		self.upload_color_slot(context, slot, source)
	}

	fn upload_color_slot(&mut self, context: &Context, slot: u32, source: Image<&[rgba8]>) -> Result {
		assert_eq!(source.stride, source.size.x);
		let gpu_image = GpuImage::new(
			&context.memory_allocator,
			&ImageCreateInfo {
				image_type: ImageType::Dim2d,
				format: Format::R8G8B8A8_SRGB,
				extent: [source.size.x.max(1), source.size.y.max(1), 1],
				usage: ImageUsage::TRANSFER_DST | ImageUsage::SAMPLED,
				..vulkan::default()
			},
			&vulkan::default(),
		)?;
		let view = ImageView::new_default(&gpu_image)?;
		let staging = Buffer::new_slice::<rgba8>(
			&context.memory_allocator,
			&BufferCreateInfo {
				usage: BufferUsage::TRANSFER_SRC,
				..vulkan::default()
			},
			&AllocationCreateInfo {
				memory_type_filter: MemoryTypeFilter::PREFER_HOST | MemoryTypeFilter::HOST_SEQUENTIAL_WRITE,
				..vulkan::default()
			},
			source.data.len() as u64,
		)?;
		staging.write()?.copy_from_slice(source.data);
		let index = slot as usize;
		if self.color_views.len() <= index {
			self.color_views.resize(index + 1, None);
		}
		self.color_views[index] = Some(view);
		self.pending_uploads.push(PendingUpload::Color {
			slot,
			image: gpu_image,
			staging,
		});
		Ok(())
	}

	fn upload_coverage_slot(&mut self, context: &Context, width: u32, height: u32, bytes: &[u8]) -> Result<u32> {
		let slot = self.next_coverage_slot;
		if slot >= MAX_COVERAGE_TEXTURES {
			return Err("coverage bindless texture array is full".into());
		}
		self.next_coverage_slot += 1;
		let gpu_image = GpuImage::new(
			&context.memory_allocator,
			&ImageCreateInfo {
				image_type: ImageType::Dim2d,
				format: Format::R8_UNORM,
				extent: [width.max(1), height.max(1), 1],
				usage: ImageUsage::TRANSFER_DST | ImageUsage::SAMPLED,
				..vulkan::default()
			},
			&vulkan::default(),
		)?;
		let view = ImageView::new_default(&gpu_image)?;
		let staging = Buffer::new_slice::<u8>(
			&context.memory_allocator,
			&BufferCreateInfo {
				usage: BufferUsage::TRANSFER_SRC,
				..vulkan::default()
			},
			&AllocationCreateInfo {
				memory_type_filter: MemoryTypeFilter::PREFER_HOST | MemoryTypeFilter::HOST_SEQUENTIAL_WRITE,
				..vulkan::default()
			},
			bytes.len() as u64,
		)?;
		staging.write()?.copy_from_slice(bytes);
		let index = slot as usize;
		if self.coverage_views.len() <= index {
			self.coverage_views.resize(index + 1, None);
		}
		self.coverage_views[index] = Some(view);
		self.pending_uploads.push(PendingUpload::Coverage {
			slot,
			image: gpu_image,
			staging,
		});
		Ok(slot)
	}

	/// Push a textured color quad referencing a slot returned by `register_color_image`.
	pub fn push_image(
		&mut self,
		slot: u32,
		rect: [f32; 4],
		uv_rect: [f32; 4],
		tint: [f32; 4],
		clip_rect: [f32; 4],
	) {
		if rect[2] <= 0.0 || rect[3] <= 0.0 || tint[3] <= 0.0 {
			return;
		}
		self.instances.push(CanvasInstance {
			rect,
			uv_rect,
			clip_rect,
			color: tint,
			border_color: [0.0; 4],
			params: [0.0; 4],
			kind_and_texture: [KIND_COLOR_QUAD, slot],
		});
	}

	fn get_or_upload_glyph(
		&mut self,
		context: &Context,
		face: &Face<'_>,
		scale: Ratio,
		glyph_id: GlyphId,
	) -> Result<GlyphEntry> {
		let scale_f = scale.num as f32 / scale.div.max(1) as f32;
		let scale_key = (scale_f * 1000.0).round().max(1.0) as u32;
		let key = GlyphKey {
			face_id: face as *const Face<'_> as usize,
			scale_key,
			glyph_id: glyph_id.0,
		};
		if let Some(&entry) = self.glyph_cache.get(&key) {
			return Ok(entry);
		}

		// Try color bitmap emoji glyph first (CBDT/CBLC PNG, e.g. NotoColorEmoji).
		let target_ppem = (face.units_per_em() as f32 * scale_f).round().clamp(1.0, u16::MAX as f32) as u16;
		if let Some(color_glyph) = font::decode_color_glyph(face, glyph_id, target_ppem) {
			let width = color_glyph.image.size.x;
			let height = color_glyph.image.size.y;
			let slot = self.register_color_image(context, color_glyph.image.as_ref())?;
			let entry = GlyphEntry::Color {
				texture_index: slot,
				width,
				height,
				offset_x: color_glyph.offset_x,
				offset_y: color_glyph.offset_y,
				pixels_per_em: color_glyph.pixels_per_em,
			};
			self.glyph_cache.insert(key, entry);
			return Ok(entry);
		}

		// Fall back to analytical outline coverage rasterization.
		let Some(bbox) = face.bbox(glyph_id) else {
			self.glyph_cache.insert(key, GlyphEntry::Empty);
			return Ok(GlyphEntry::Empty);
		};
		let linear = font::rasterize(face, scale, glyph_id, bbox);
		let width = linear.size.x;
		let height = linear.size.y;
		let bytes: Vec<u8> = linear
			.data
			.iter()
			.map(|&v| (v * 255.0 + 0.5).clamp(0.0, 255.0) as u8)
			.collect();
		let slot = self.upload_coverage_slot(context, width, height, &bytes)?;
		let bearing_x = face.glyph_hor_side_bearing(glyph_id).unwrap_or(0) as i32;
		let entry = GlyphEntry::Coverage {
			texture_index: slot,
			width,
			height,
			bearing_x,
			top_y: scale.iceil(bbox.max.y),
		};
		self.glyph_cache.insert(key, entry);
		Ok(entry)
	}

	/// Lay out and enqueue styled text quads into the current frame's draw list.
	pub fn push_text<D: AsRef<str> + AsRef<[Attribute<Style>]>>(
		&mut self,
		context: &Context,
		view: &View<'_, D>,
		target_size: size,
		scale: Ratio,
		offset: int2,
		clip_rect: [f32; 4],
	) -> Result {
		let font = &view.font;
		let text_str: &str = view.data.as_ref();
		let styles_slice: &[Attribute<Style>] = view.data.as_ref();
		let scale_f = scale.num as f32 / scale.div.max(1) as f32;
		let line_height = font[0].height() as f32;
		let ascender = font[0].ascender() as f32;
		let default_color = [view.color.r, view.color.g, view.color.b, 1.0];

		let (mut active_style, mut styles_iter) = (None::<&Attribute<Style>>, styles_slice.iter().peekable());
		let clip_bottom = (target_size.y / scale) as i32 - offset.y;

		for (line_index, line) in text::line_ranges(text_str).enumerate() {
			let line_y_font = (line_index as i32) * (font[0].height() as i32);
			if line_y_font >= clip_bottom {
				break;
			}
			let baseline_y = (offset.y as f32 + line_index as f32 * line_height + ascender) * scale_f;
			if baseline_y - line_height * scale_f > clip_rect[3] {
				break;
			}
			for glyph in text::layout(font, &line).into_iter() {
				let byte_index = line.byte_start + glyph.byte_index;
				active_style = active_style.filter(|s| s.contains(&byte_index));
				while let Some(next) = styles_iter.peek() {
					if next.end <= byte_index {
						styles_iter.next();
					} else if next.contains(&byte_index) {
						active_style = styles_iter.next();
					} else {
						break;
					}
				}
				let color = active_style
					.map(|s| [s.attribute.color.r, s.attribute.color.g, s.attribute.color.b, 1.0])
					.unwrap_or(default_color);

				let entry = self.get_or_upload_glyph(context, glyph.face, scale, glyph.id)?;
				match entry {
					GlyphEntry::Empty => {}
					GlyphEntry::Coverage {
						texture_index,
						width,
						height,
						bearing_x,
						top_y,
					} => {
						let x = (offset.x as f32 + glyph.x as f32 + bearing_x as f32) * scale_f;
						let y = baseline_y - top_y as f32;
						let w = width as f32;
						let h = height as f32;
						if x + w < clip_rect[0] || x >= clip_rect[2] || y + h < clip_rect[1] || y >= clip_rect[3] {
							continue;
						}
						self.instances.push(CanvasInstance {
							rect: [x, y, w, h],
							uv_rect: [0.0, 0.0, 1.0, 1.0],
							clip_rect,
							color,
							border_color: [0.0; 4],
							params: [0.0; 4],
							kind_and_texture: [KIND_COVERAGE_GLYPH, texture_index],
						});
					}
					GlyphEntry::Color {
						texture_index,
						width,
						height,
						offset_x,
						offset_y,
						pixels_per_em,
					} => {
						let target_ppem = font[0].units_per_em() as f32 * scale_f;
						let emoji_scale = if pixels_per_em > 0 {
							target_ppem / pixels_per_em as f32
						} else {
							1.0
						};
						let w = width as f32 * emoji_scale;
						let h = height as f32 * emoji_scale;
						let x = (offset.x as f32 + glyph.x as f32) * scale_f + offset_x as f32 * emoji_scale;
						let y = baseline_y - offset_y as f32 * emoji_scale - h;
						if x + w < clip_rect[0] || x >= clip_rect[2] || y + h < clip_rect[1] || y >= clip_rect[3] {
							continue;
						}
						self.instances.push(CanvasInstance {
							rect: [x, y, w, h],
							uv_rect: [0.0, 0.0, 1.0, 1.0],
							clip_rect,
							color: [1.0, 1.0, 1.0, 1.0],
							border_color: [0.0; 4],
							params: [0.0; 4],
							kind_and_texture: [KIND_COLOR_QUAD, texture_index],
						});
					}
				}
			}
		}
		Ok(())
	}

	/// Flush queued texture uploads and draw all enqueued instances onto `target`.
	pub fn flush(
		&mut self,
		context: &Context,
		commands: &mut Commands,
		target: Arc<ImageView>,
		clear: bool,
	) -> Result {
		// 1. Record image copy commands for any newly uploaded glyphs or images.
		let uploads = std::mem::take(&mut self.pending_uploads);
		if !uploads.is_empty() {
			let mut coverage_writes: Vec<(u32, DescriptorImageInfo<'_>)> = Vec::new();
			let mut color_writes: Vec<(u32, DescriptorImageInfo<'_>)> = Vec::new();
			for upload in uploads {
				match upload {
					PendingUpload::Coverage { slot, image, staging } => {
						commands.copy_buffer_to_image(CopyBufferToImageInfo::new(staging, image))?;
						if let Some(Some(view)) = self.coverage_views.get(slot as usize) {
							coverage_writes.push((
								slot,
								DescriptorImageInfo {
									image_view: Some(view),
									..Default::default()
								},
							));
						}
					}
					PendingUpload::Color { slot, image, staging } => {
						commands.copy_buffer_to_image(CopyBufferToImageInfo::new(staging, image))?;
						if let Some(Some(view)) = self.color_views.get(slot as usize) {
							color_writes.push((
								slot,
								DescriptorImageInfo {
									image_view: Some(view),
									..Default::default()
								},
							));
						}
					}
				}
			}

			// Update bindless descriptor set slots in-place (UPDATE_AFTER_BIND + UPDATE_UNUSED_WHILE_PENDING).
			let mut descriptor_writes = Vec::with_capacity(coverage_writes.len() + color_writes.len());
			for (slot, info) in &coverage_writes {
				descriptor_writes.push(WriteDescriptorSet::image_array(2, *slot, std::slice::from_ref(info)));
			}
			for (slot, info) in &color_writes {
				descriptor_writes.push(WriteDescriptorSet::image_array(3, *slot, std::slice::from_ref(info)));
			}
			if !descriptor_writes.is_empty() {
				unsafe {
					self.descriptor_set.update_by_ref(&descriptor_writes, &[])?;
				}
			}
		}

		let extent = target.image().extent();
		let viewport_size = [extent[0] as f32, extent[1] as f32];

		if self.instances.is_empty() && !clear {
			return Ok(());
		}

		// 2. Upload viewport uniforms and instance buffer.
		*self.uniform_buffer.write()? = CanvasUniforms {
			viewport_size,
			_padding: [0.0; 2],
		};

		let instance_count = self.instances.len();
		let ring_slot = self.instance_ring_index;
		if instance_count > 0 {
			self.instance_ring_index = (self.instance_ring_index + 1) % self.instance_buffers.len();
			if self.instance_buffers[ring_slot].is_none() || self.instance_capacities[ring_slot] < instance_count {
				let new_capacity = instance_count.next_power_of_two().max(256);
				let buf = Buffer::new_slice::<CanvasInstance>(
					&context.memory_allocator,
					&BufferCreateInfo {
						usage: BufferUsage::VERTEX_BUFFER,
						..vulkan::default()
					},
					&AllocationCreateInfo {
						memory_type_filter: MemoryTypeFilter::PREFER_HOST | MemoryTypeFilter::HOST_SEQUENTIAL_WRITE,
						..vulkan::default()
					},
					new_capacity as u64,
				)?;
				self.instance_buffers[ring_slot] = Some(buf);
				self.instance_capacities[ring_slot] = new_capacity;
			}
			let buffer = self.instance_buffers[ring_slot].as_ref().unwrap();
			buffer.write()?[..instance_count].copy_from_slice(&self.instances);
		}

		// 3. Render pass (single instanced draw call).
		commands.begin_rendering(RenderingInfo {
			color_attachments: vec![Some(RenderingAttachmentInfo {
				load_op: if clear { AttachmentLoadOp::Clear } else { AttachmentLoadOp::Load },
				store_op: AttachmentStoreOp::Store,
				clear_value: clear.then_some([0.0, 0.0, 0.0, 0.0].into()),
				..RenderingAttachmentInfo::new(target)
			})],
			..vulkan::default()
		})?;

		if instance_count > 0 {
			let buffer = self.instance_buffers[ring_slot].as_ref().unwrap().clone();
			commands
				.set_viewport(
					0,
					[Viewport {
						extent: viewport_size,
						..Default::default()
					}]
					.into_iter()
					.collect(),
				)?
				.bind_pipeline_graphics(self.pipeline.clone())?
				.bind_descriptor_sets(
					PipelineBindPoint::Graphics,
					self.pipeline_layout.clone(),
					0,
					self.descriptor_set.clone(),
				)?
				.bind_vertex_buffers(0, buffer)?;
			unsafe {
				commands.draw(6, instance_count as u32, 0, 0)?;
			}
		}

		commands.end_rendering()?;
		Ok(())
	}
}
