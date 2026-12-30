// FIXME: split into own crate

pub use std::sync::Arc;
pub use vulkano::format::Format;
use vulkano::{
	command_buffer::allocator::StandardCommandBufferAllocator,
	descriptor_set::allocator::StandardDescriptorSetAllocator,
	device::{Device, Queue},
	memory::allocator::{DeviceLayout, StandardMemoryAllocator, suballocator::BumpAllocator},
};

#[derive(Clone)]
pub struct Context {
	pub device: Arc<Device>,
	pub queue: Arc<Queue>,
	pub memory_allocator: Arc<StandardMemoryAllocator>,
	pub command_buffer_allocator: Arc<StandardCommandBufferAllocator>,
	pub descriptor_set_allocator: Arc<StandardDescriptorSetAllocator>,
	pub format: Format,
}

use vulkano::command_buffer::{AutoCommandBufferBuilder, PrimaryAutoCommandBuffer};
pub type Commands = AutoCommandBufferBuilder<PrimaryAutoCommandBuffer>;

pub use vulkano::image::{Image, ImageCreateInfo, ImageType, ImageUsage, view::ImageView};

pub use vulkano::buffer::subbuffer::BufferContents;
pub use vulkano::pipeline::graphics::vertex_input::Vertex;
pub use vulkano::{Validated, VulkanError};
pub type Error = Validated<VulkanError>;
pub type VulkanResult<T = (), E = Validated<VulkanError>> = std::result::Result<T, E>;
pub type Result<T = (), E = Box<dyn std::error::Error>> = std::result::Result<T, E>;
pub fn default<T: Default>() -> T {
	Default::default()
}
pub use vulkano::descriptor_set::{DescriptorBufferInfo, DescriptorImageInfo, WriteDescriptorSet, layout::DescriptorType};
pub use vulkano::pipeline::graphics::input_assembly::PrimitiveTopology;
use vulkano::{
	buffer::allocator::{BufferAllocator, BufferAllocatorCreateInfo},
	command_buffer::{RenderingAttachmentInfo, RenderingInfo},
	descriptor_set::DescriptorSet,
	pipeline::{
		DynamicState, GraphicsPipeline, PipelineBindPoint, PipelineLayout, PipelineShaderStageCreateInfo,
		graphics::{
			GraphicsPipelineCreateInfo,
			color_blend::{AttachmentBlend, BlendFactor, BlendOp, ColorBlendAttachmentState, ColorBlendState},
			depth_stencil::{CompareOp, DepthState, DepthStencilState},
			input_assembly::InputAssemblyState,
			rasterization::{CullMode, RasterizationState},
			subpass::PipelineRenderingCreateInfo,
			vertex_input::VertexDefinition,
			viewport::Viewport,
		},
	},
	render_pass::{AttachmentLoadOp, AttachmentStoreOp},
	shader::ShaderModule,
};

pub trait Shader {
	type Uniforms: BufferContents + Copy;
	type Vertex: Vertex;
	const NAME: &'static str;
	fn load(device: &Arc<Device>) -> Result<Arc<ShaderModule>, VulkanError>;
}

pub struct Pass<S> {
	pub pipeline: Arc<GraphicsPipeline>,
	uniform_buffer: BufferAllocator<BumpAllocator>,
	_marker: std::marker::PhantomData<S>,
}

impl<S: Shader> Pass<S> {
	pub fn new(
		Context { device, format, memory_allocator, .. }: &Context, depth: bool, topology: PrimitiveTopology, blend: bool,
	) -> Result<Self, Box<dyn std::error::Error>> {
		let shader = S::load(&device)?;
		let [vertex, fragment] = ["vertex", "fragment"].map(|name| shader.entry_point(name).unwrap());
		let vertex_input_state = (!S::Vertex::per_vertex().members.is_empty()).then_some(S::Vertex::per_vertex().definition(&vertex)?);
		let ref stages = [&vertex, &fragment].map(|entry_point| PipelineShaderStageCreateInfo::new(&entry_point));
		let layout = PipelineLayout::from_stages(&device, stages)?;
		let pipeline = GraphicsPipeline::new(
			&device,
			None,
			&GraphicsPipelineCreateInfo {
				stages,
				vertex_input_state: vertex_input_state.or(Some(default())).as_ref(),
				input_assembly_state: Some(&InputAssemblyState { topology, ..default() }),
				viewport_state: Some(&default()),
				rasterization_state: Some(&RasterizationState { cull_mode: CullMode::Back, ..default() }),
				depth_stencil_state: depth.then_some(&DepthStencilState {
					depth: Some(DepthState { compare_op: CompareOp::LessOrEqual, ..DepthState::simple() }),
					..default()
				}),
				multisample_state: Some(&default()),
				//color_blend_state: Some(&ColorBlendState{attachments: &[ColorBlendAttachmentState::default()], ..default()}),
				color_blend_state: Some(&ColorBlendState {
					attachments: &[ColorBlendAttachmentState {
						blend: blend.then_some(AttachmentBlend {
						    color_blend_op: BlendOp::Add,
						    src_color_blend_factor: BlendFactor::One,
						    dst_color_blend_factor: BlendFactor::OneMinusSrcAlpha,
						    alpha_blend_op: BlendOp::Add,
						    src_alpha_blend_factor: BlendFactor::One,
						    dst_alpha_blend_factor: BlendFactor::OneMinusSrcAlpha,
						}),
						..default()
					}],
					..default()
				}),
				dynamic_state: &[DynamicState::Viewport],
				subpass: Some(
					(&PipelineRenderingCreateInfo {
						color_attachment_formats: &[Some(*format)],
						depth_attachment_format: depth.then_some(Format::D16_UNORM),
						..default()
					})
						.into(),
				),
				..GraphicsPipelineCreateInfo::new(&layout)
			},
		)?;
		let uniform_buffer = BufferAllocator::new(
			&memory_allocator,
			&BufferAllocatorCreateInfo {
				block_size: 128,
				buffer_usage: BufferUsage::UNIFORM_BUFFER,
				memory_type_filter: MemoryTypeFilter::HOST_SEQUENTIAL_WRITE,
				..default()
			},
		);
		Ok(Self { pipeline, uniform_buffer, _marker: default() })
	}

	pub fn begin_rendering(
		&mut self, Context { descriptor_set_allocator, .. }: &Context, commands: &mut Commands, target: Arc<ImageView>,
		depth: Option<Arc<ImageView>>, clear: bool, uniforms: &S::Uniforms, additional_descriptor_sets: &[WriteDescriptorSet],
	) -> Result {
		let [extent @ .., _] = target.image().extent().map(|u32| u32 as f32);
		commands
			.begin_rendering(RenderingInfo {
				color_attachments: vec![Some(RenderingAttachmentInfo {
					load_op: if clear { AttachmentLoadOp::Clear } else { AttachmentLoadOp::Load },
					store_op: AttachmentStoreOp::Store,
					clear_value: clear.then_some([0., 0., 0., 0.].into()),
					..RenderingAttachmentInfo::new(target)
				})],
				depth_attachment: depth.map(|depth| RenderingAttachmentInfo {
					load_op: if clear { AttachmentLoadOp::Clear } else { AttachmentLoadOp::Load },
					store_op: AttachmentStoreOp::Store,
					clear_value: clear.then_some((1.).into()),
					..RenderingAttachmentInfo::new(depth)
				}),
				..default()
			})?
			.set_viewport(0, [Viewport { extent, ..default() }].into_iter().collect())?
			.bind_pipeline_graphics(self.pipeline.clone())?;
		let ref layout = self.pipeline.layout().set_layouts()[0];
		let uniform_buffers =
			layout.descriptor_counts().into_iter().find(|&&(t, _)| t == DescriptorType::UniformBuffer).map(|&(_, c)| c).unwrap_or(0);
		if uniform_buffers > 0 || additional_descriptor_sets.len() > 0 {
			assert!(uniform_buffers <= 1);
			let mut descriptor_sets = vec![];
			if uniform_buffers > 0 {
				let buffer = self.uniform_buffer.allocate(DeviceLayout::for_value(uniforms).unwrap()).unwrap(); //FIXME: leak?
				let buffer = Subbuffer::from(buffer.buffer.clone()).slice(buffer.as_range()).reinterpret::<S::Uniforms>();
				*buffer.write().unwrap() = *uniforms;
				let descriptor_buffer_info = DescriptorBufferInfo { buffer: Some(buffer.buffer()), offset: buffer.offset(), range: None };
				descriptor_sets.push(WriteDescriptorSet::buffer(0, &descriptor_buffer_info));
				descriptor_sets.extend(additional_descriptor_sets.into_iter().cloned());
				commands.bind_descriptor_sets(
					PipelineBindPoint::Graphics,
					self.pipeline.layout().clone(),
					0,
					DescriptorSet::new(&descriptor_set_allocator.clone(), &layout.clone(), &descriptor_sets, &[])?,
				)?;
			} else {
				descriptor_sets.extend(additional_descriptor_sets.into_iter().cloned());
				commands.bind_descriptor_sets(
					PipelineBindPoint::Graphics,
					self.pipeline.layout().clone(),
					0,
					DescriptorSet::new(&descriptor_set_allocator.clone(), &layout.clone(), &descriptor_sets, &[])?,
				)?;
			}
		}
		Ok(())
	}
}

pub use bytemuck;
#[macro_export]
macro_rules! shader {
	{$name:ident} => {
		pub(crate) mod $name {
			use {std::sync::Arc, vulkano::{Validated, VulkanError, device::Device, shader::{ShaderModule, ShaderModuleCreateInfo}}};
			pub use $crate::vulkan::bytemuck;
			vulkano_spirv::shader!{$name}
			pub struct Shader;
			impl $crate::vulkan::Shader for Shader {
				type Uniforms = self::Uniforms;
				type Vertex = self::Vertex;
				const NAME: &'static str = stringify!($name);
				fn load(device: &Arc<Device>) -> Result<Arc<ShaderModule>, VulkanError> {
					unsafe extern "C" {
						#[link_name=concat!(concat!("_binary_", stringify!($name)), "_spv_start")] static start: [u8; 1];
						#[link_name=concat!(concat!("_binary_", stringify!($name)), "_spv_end")] static end: [u8; 1];
					}
					unsafe{ShaderModule::new(device,
						&ShaderModuleCreateInfo::new(&bytemuck::allocation::pod_collect_to_vec(std::slice::from_raw_parts(start.as_ptr(), end.as_ptr().offset_from(start.as_ptr()) as usize))))}
				}
			}
			pub type Pass = $crate::vulkan::Pass<Shader>;
		}
	}
}

use vulkano::buffer::AllocateBufferError;
pub use vulkano::buffer::{BufferUsage, Subbuffer};
use vulkano::{
	buffer::{Buffer, BufferCreateInfo},
	memory::allocator::{AllocationCreateInfo, MemoryTypeFilter},
};

pub fn buffer<T: BufferContents>(
	Context { memory_allocator, .. }: &Context, usage: BufferUsage, len: usize,
) -> Result<Subbuffer<[T]>, Validated<AllocateBufferError>> {
	Buffer::new_slice(
		&memory_allocator,
		&BufferCreateInfo { usage, ..default() },
		&AllocationCreateInfo {
			memory_type_filter: {
				type O = MemoryTypeFilter;
				O::PREFER_DEVICE | O::HOST_SEQUENTIAL_WRITE
			},
			..default()
		},
		len as u64,
	)
}

pub fn from_iter<T: BufferContents, I: IntoIterator<Item = T>>(
	Context { memory_allocator, .. }: &Context, usage: BufferUsage, iter: I,
) -> Result<Subbuffer<[T]>, Validated<AllocateBufferError>>
where
	I::IntoIter: ExactSizeIterator,
{
	Buffer::from_iter(
		&memory_allocator,
		&BufferCreateInfo { usage, ..default() },
		&AllocationCreateInfo {
			memory_type_filter: {
				type O = MemoryTypeFilter;
				O::PREFER_DEVICE | O::HOST_SEQUENTIAL_WRITE
			},
			..default()
		},
		iter,
	)
}

pub fn from_slice<T: BufferContents + Copy>(Context { memory_allocator, .. }: &Context, usage: BufferUsage, slice: &[T]) -> Result<Subbuffer<[T]>> {
	let buffer = Buffer::new_slice::<T>(
		memory_allocator,
		&BufferCreateInfo { usage, ..default() },
		&AllocationCreateInfo {
			memory_type_filter: {
				type O = MemoryTypeFilter;
				O::PREFER_DEVICE | O::HOST_SEQUENTIAL_WRITE
			},
			..default()
		},
		slice.len() as u64,
	)?;
	buffer.write()?.copy_from_slice(slice);
	Ok(buffer)
}

use vulkano::command_buffer::CopyBufferToImageInfo;

use image::{Image as CPUImage, rgba8};
pub fn image(
	context @ Context { memory_allocator, .. }: &Context, commands: &mut Commands, CPUImage { data, size, stride }: CPUImage<&[rgba8]>,
) -> Result<Arc<Image>> {
	assert_eq!(stride, size.x);
	use {CopyBufferToImageInfo, Format, ImageCreateInfo, ImageType, ImageUsage, default, from_iter};
	let image = Image::new(
		&memory_allocator,
		&ImageCreateInfo {
			image_type: ImageType::Dim2d,
			format: {
				assert_eq!(std::mem::size_of::<rgba8>(), 4);
				Format::R8G8B8A8_SRGB
			},
			extent: [size.x, size.y, 1],
			usage: ImageUsage::TRANSFER_DST | ImageUsage::SAMPLED,
			..default()
		},
		&default(),
	)?;
	let buffer = from_iter(context, BufferUsage::TRANSFER_SRC, data.into_iter().copied())?;
	commands.copy_buffer_to_image(CopyBufferToImageInfo::new(buffer, image.clone()))?;
	Ok(image)
}

use vulkano::image::sampler::{Filter, Sampler, SamplerCreateInfo};
pub fn linear(Context { device, .. }: &Context) -> Arc<Sampler> {
	Sampler::new(&device, &SamplerCreateInfo { mag_filter: Filter::Linear, min_filter: Filter::Linear, ..default() }).unwrap()
}
