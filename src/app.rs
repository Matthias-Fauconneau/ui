#[cfg(target_os = "android")]
#[path = "android.rs"]
mod android;
#[cfg(target_os = "android")]
pub use android::{
	hide_soft_input, run_android, run_android_with_gpu, run_android_with_trigger, run_android_with_trigger_and_gpu, show_soft_input,
};

#[cfg(not(target_os = "android"))]
#[path = "wayland.rs"]
mod wayland;
#[cfg(not(target_os = "android"))]
use wayland::*;

#[cfg(not(target_os = "android"))]
use {
	crate::{Event, EventContext, Result, Widget},
	vector::{num::zero, xy},
};

#[cfg(not(target_os = "android"))]
use {
	std::sync::Arc,
	vulkano::{
		VulkanLibrary,
		buffer::{Buffer as VkBuffer, BufferCreateInfo, BufferUsage, Subbuffer},
		command_buffer::{
			AutoCommandBufferBuilder, CommandBufferSubmitInfo, CommandBufferUsage, CopyImageInfo, CopyImageToBufferInfo,
			PrimaryAutoCommandBuffer, PrimaryCommandBufferAbstract, SubmitInfo, allocator::StandardCommandBufferAllocator,
		},
		descriptor_set::allocator::StandardDescriptorSetAllocator,
		device::{Device, DeviceCreateInfo, DeviceExtensions, DeviceFeatures, QueueCreateInfo, QueueFlags, physical::PhysicalDeviceType},
		format::{Format, FormatFeatures},
		image::{Image, ImageAspect, ImageCreateInfo, ImageMemory, ImageTiling, ImageUsage, view::ImageView},
		instance::{Instance, InstanceCreateInfo, InstanceExtensions},
		memory::{
			ExternalMemoryHandleType, ExternalMemoryHandleTypes,
			allocator::{
				AllocationCreateInfo, GenericMemoryAllocatorCreateInfo, MemoryAllocatePreference, MemoryTypeFilter, StandardMemoryAllocator,
			},
		},
		sync::{
			fence::{ExternalFenceHandleType, ExternalFenceHandleTypes, Fence, FenceCreateInfo},
			future::GpuFuture,
		},
	},
};

#[cfg(not(target_os = "android"))]
use crate::vulkan::{Commands, Context, default};
#[cfg(target_os = "android")]
use vulkano::device::physical::PhysicalDeviceType;

pub fn new_trigger() -> rustix::io::Result<std::os::fd::OwnedFd> {
	rustix::event::eventfd(0, rustix::event::EventfdFlags::empty())
}
pub fn trigger(fd: impl std::os::fd::AsFd) -> rustix::io::Result<()> {
	if rustix::io::write(fd, &1u64.to_ne_bytes())? != 8 { Err(rustix::io::Errno::XFULL) } else { Ok(()) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuPreference {
	Discrete,
	Integrated,
}

impl GpuPreference {
	pub fn priority(self, device_type: PhysicalDeviceType) -> Option<u8> {
		match (self, device_type) {
			(Self::Discrete, PhysicalDeviceType::DiscreteGpu) | (Self::Integrated, PhysicalDeviceType::IntegratedGpu) => Some(0),
			(Self::Discrete, PhysicalDeviceType::IntegratedGpu) | (Self::Integrated, PhysicalDeviceType::DiscreteGpu) => Some(1),
			_ => None,
		}
	}
}

#[cfg(not(target_os = "android"))]
pub fn run<'t>(title: &str, app: Box<dyn std::ops::FnOnce(&Context, &mut Commands) -> Result<Box<dyn Widget + 't>> + 't>) -> Result {
	run_with_gpu(title, GpuPreference::Integrated, app)
}
#[cfg(not(target_os = "android"))]
pub fn run_with_gpu<'t>(
	title: &str, gpu: GpuPreference, app: Box<dyn std::ops::FnOnce(&Context, &mut Commands) -> Result<Box<dyn Widget + 't>> + 't>,
) -> Result {
	run_with_trigger_and_gpu(new_trigger()?, title, gpu, app)
}
#[cfg(not(target_os = "android"))]
pub fn run_with_trigger<'t>(
	trigger: impl std::os::fd::AsFd, title: &str, app: Box<dyn std::ops::FnOnce(&Context, &mut Commands) -> Result<Box<dyn Widget + 't>> + 't>,
) -> Result {
	run_with_trigger_and_gpu(trigger, title, GpuPreference::Integrated, app)
}
#[cfg(not(target_os = "android"))]
pub fn run_with_trigger_and_gpu<'t>(
	ref trigger: impl std::os::fd::AsFd, title: &str, gpu: GpuPreference,
	app: Box<dyn std::ops::FnOnce(&Context, &mut Commands) -> Result<Box<dyn Widget + 't>> + 't>,
) -> Result {
	let vulkan = unsafe { VulkanLibrary::new() }.unwrap();
	let ref enabled_extensions = InstanceExtensions { ext_debug_utils: true, ..default() };
	let enabled_layers = if cfg!(debug_assertions) { &["VK_LAYER_KHRONOS_validation"] as &[_] } else { &[] };
	let instance = Instance::new(&vulkan, &InstanceCreateInfo { enabled_extensions, enabled_layers, ..default() })?;
	let ref enabled_extensions = DeviceExtensions {
		ext_image_drm_format_modifier: true,
		ext_external_memory_dma_buf: true,
		ext_dynamic_rendering_unused_attachments: true,
		khr_timeline_semaphore: true,
		khr_external_fence_fd: true,
		..default()
	};
	// FIXME: select from wayland dmabuf feedback when GpuPreference is not explicit
	let mut candidates: Vec<_> = instance
		.enumerate_physical_devices()?
		.into_iter()
		.filter_map(|p| {
			let priority = gpu.priority(p.properties().device_type)?;
			if !p.supported_extensions().contains(enabled_extensions) {
				return None;
			}
			let (i, _) = p.queue_family_properties().iter().enumerate().find(|&(_, q)| q.queue_flags.intersects(QueueFlags::GRAPHICS))?;
			Some((priority, p, i as u32))
		})
		.collect();
	candidates.sort_by_key(|(priority, _, _)| *priority);
	let (_, physical_device, queue_family_index) = candidates.into_iter().next().unwrap();

	let format = Format::B8G8R8A8_SRGB; // B8G8R8_SRGB is not compatible as dmabuf color attachment
	let linear_dmabuf_color_attachment =
		physical_device.format_properties(format).format_features(ImageTiling::DrmFormatModifier, &[0]).contains(FormatFeatures::COLOR_ATTACHMENT);
	let (device, queues) = Device::new(
		&physical_device,
		&DeviceCreateInfo {
			enabled_extensions,
			queue_create_infos: &[QueueCreateInfo { queue_family_index, ..default() }],
			enabled_features: &DeviceFeatures {
				dynamic_rendering: true,
				dynamic_rendering_unused_attachments: true,
				multi_draw_indirect: true,
				draw_indirect_first_instance: true,
				shader_int64: true,
				shader_buffer_int64_atomics: true,
				fill_mode_non_solid: physical_device.supported_features().fill_mode_non_solid,
				runtime_descriptor_array: physical_device.supported_features().runtime_descriptor_array,
				shader_sampled_image_array_non_uniform_indexing: physical_device.supported_features().shader_sampled_image_array_non_uniform_indexing,
				descriptor_binding_partially_bound: physical_device.supported_features().descriptor_binding_partially_bound,
				descriptor_binding_sampled_image_update_after_bind: physical_device.supported_features().descriptor_binding_sampled_image_update_after_bind,
				descriptor_binding_update_unused_while_pending: physical_device.supported_features().descriptor_binding_update_unused_while_pending,
				..default()
			},
			..default()
		},
	)?;
	let [queue] = queues.try_into().unwrap();

	let ref memory_types = physical_device.memory_properties().memory_types;
	let ref export_handle_types = vec![ExternalMemoryHandleTypes::DMA_BUF; memory_types.len()];
	let ref block_sizes = vec![256 * 1024 * 1024; memory_types.len()];
	let dmabuf_memory_allocator =
		Arc::new(StandardMemoryAllocator::new(&device, &GenericMemoryAllocatorCreateInfo { block_sizes, export_handle_types, ..default() }));
	let ref mut context = Context {
		memory_allocator: Arc::new(StandardMemoryAllocator::new(&device, &default())),
		command_buffer_allocator: Arc::new(StandardCommandBufferAllocator::new(&device, &default())),
		descriptor_set_allocator: Arc::new(StandardDescriptorSetAllocator::new(&device, &default())),
		device,
		queue,
		format,
	};

	let mut commands = AutoCommandBufferBuilder::primary(
		context.command_buffer_allocator.clone(),
		context.queue.queue_family_index(),
		CommandBufferUsage::OneTimeSubmit,
	)?;
	let mut app = app(context, &mut commands)?;

	let ref server = Server::connect();
	let display = Display { server, id: 1 };
	let ref registry = server.new("registry");
	display.get_registry(registry);
	let ([compositor, wm_base, seat, dmabuf, shm, output], []) =
		server.globals(registry, ["wl_compositor", "xdg_wm_base", "wl_seat", "zwp_linux_dmabuf_v1", "wl_shm", "wl_output"], []);
	let ref compositor = Compositor { server, id: compositor };
	let ref wm_base = WmBase { server, id: wm_base };
	let ref seat = Seat { server, id: seat };
	let ref dmabuf = DMABuf { server, id: dmabuf };
	let ref shm = Shm { server, id: shm };
	let ref output = Output { server, id: output };
	//let ref syncobj = SyncObj{server, id: drm_syncobj};

	let ref pointer = server.new("pointer");
	seat.get_pointer(pointer);
	let ref keyboard = server.new("keyboard");
	seat.get_keyboard(keyboard);

	struct Surface<'t> {
		surface: wayland::Surface<'t>,
		//syncobj_surface: SyncObjSurface<'t>,
		xdg_surface: XdgSurface<'t>,
		toplevel: Toplevel<'t>,
		can_paint: bool,
		callback: Option<Callback<'t>>,
		done: bool,
	}
	impl<'t> Surface<'t> {
		fn new(
			server: &'t wayland::Server, compositor: &Compositor, /*syncobj: &SyncObj,*/ wm_base: &WmBase, title: &str,
			fullscreen: Option<&Output>,
		) -> Self {
			let surface = server.new("surface");
			compositor.create_surface(&surface);
			//let syncobj_surface = server.new("syncobj_surface");
			//syncobj.get_surface(&syncobj_surface, &surface);
			let xdg_surface = server.new("xdg_surface");
			wm_base.get_xdg_surface(&xdg_surface, &surface);
			let toplevel = server.new("toplevel");
			xdg_surface.get_toplevel(&toplevel);
			toplevel.set_title(title);
			if let Some(output) = fullscreen {
				toplevel.set_fullscreen(Some(output));
			}
			surface.commit();
			Self { surface, /*syncobj_surface,*/ xdg_surface, toplevel, can_paint: false, callback: None, done: true }
		}
	}
	let mut window = Surface::new(server, compositor, /*syncobj,*/ wm_base, title, if true { Some(output) } else { None });

	let ref feedback: dmabuf::Feedback = server.new("feedback");
	dmabuf.get_surface_feedback(feedback, &window.surface);

	/*struct DrmCard(std::fs::File);
	impl std::os::fd::AsFd for DrmCard { fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> { self.0.as_fd() } }
	impl drm::Device for DrmCard {}
	impl drm::control::Device for DrmCard {}
	let drm = DrmCard(std::fs::File::open(drm::node::DrmNode::from_dev_id({let p = physical_device.properties(); rustix::fs::makedev(p.primary_major.unwrap() as u32, p.primary_minor.unwrap() as u32)})?.dev_path().unwrap())?);
	use drm::control::Device as _;*/

	/*let mut acquire_point = 0;
	let acquire = Semaphore::new(&context.device, &SemaphoreCreateInfo{semaphore_type: SemaphoreType::Timeline, initial_value: 0, export_handle_types: ExternalSemaphoreHandleTypes::OPAQUE_FD, ..default()})?;
	let acquire_fd = unsafe{acquire.export_fd(ExternalSemaphoreHandleType::OpaqueFd)}?;
	let wl_acquire = server.new("acquire");
	syncobj.import_timeline(&wl_acquire, unsafe{std::os::fd::BorrowedFd::borrow_raw(acquire_fd)});
	let _drm_acquire = drm.fd_to_syncobj(unsafe{std::os::fd::BorrowedFd::borrow_raw(acquire_fd)})?;

	let mut release_point = 0;
	let release = Semaphore::new(&context.device, &SemaphoreCreateInfo{semaphore_type: SemaphoreType::Timeline, initial_value: 0, export_handle_types: ExternalSemaphoreHandleTypes::OPAQUE_FD, ..default()})?;
	let release_fd = unsafe{release.export_fd(ExternalSemaphoreHandleType::OpaqueFd)}?;
	let wl_release = server.new("release");
	syncobj.import_timeline(&wl_release, unsafe{std::os::fd::BorrowedFd::borrow_raw(release_fd)});
	let _drm_release = drm.fd_to_syncobj(unsafe{std::os::fd::BorrowedFd::borrow_raw(release_fd)})?;*/

	commands.build()?.execute(context.queue.clone())?.then_signal_fence_and_flush()?.wait(None)?;

	#[repr(C)]
	struct DmaBufImportSyncFile {
		flags: u32,
		fd: i32,
	}
	const DMA_BUF_SYNC_WRITE: u32 = 1 << 1;
	const DMA_BUF_IOCTL_IMPORT_SYNC_FILE: rustix::ioctl::Opcode = rustix::ioctl::opcode::write::<DmaBufImportSyncFile>(b'b', 3);
	let import_sync_file = |dmabuf_fd: &std::os::fd::OwnedFd, sync_fd: &std::os::fd::OwnedFd| -> rustix::io::Result<()> {
		use std::os::fd::AsRawFd;
		let ctl = unsafe {
			rustix::ioctl::Setter::<DMA_BUF_IOCTL_IMPORT_SYNC_FILE, DmaBufImportSyncFile>::new(DmaBufImportSyncFile {
				flags: DMA_BUF_SYNC_WRITE,
				fd: sync_fd.as_raw_fd(),
			})
		};
		unsafe { rustix::ioctl::ioctl(dmabuf_fd, ctl) }
	};
	let submit_with_sync_fd = |cmd: &Arc<PrimaryAutoCommandBuffer>, fence: &Arc<Fence>| -> Result<std::os::fd::OwnedFd> {
		use std::os::fd::FromRawFd;
		unsafe {
			context.queue.with(|mut q| {
				q.submit(&[SubmitInfo { command_buffers: &[CommandBufferSubmitInfo::new(cmd.as_raw())], ..default() }], Some(fence))
			})
		}?;
		Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fence.export_fd(ExternalFenceHandleType::SyncFd)?) })
	};

	struct DmabufSlot<'t> {
		image: Arc<Image>,
		dmabuf_fd: std::os::fd::OwnedFd,
		buffer: Buffer<'t>,
		render_target: Option<(Arc<Image>, Arc<ImageView>)>,
		fence: Arc<Fence>,
		in_flight: Option<(Arc<PrimaryAutoCommandBuffer>, std::os::fd::OwnedFd)>,
		released: bool,
	}
	let mut dmabuf_slots: [Option<DmabufSlot>; 3] = [None, None, None];
	struct ShmSlot<'t> {
		_fd: std::os::fd::OwnedFd,
		ptr: *mut core::ffi::c_void,
		len: usize,
		extent: [u32; 3],
		_pool: shm::Pool<'t>,
		buffer: Buffer<'t>,
		fence: Arc<Fence>,
		cmd: Option<Arc<PrimaryAutoCommandBuffer>>,
		released: bool,
	}
	let wait_sync_fd = |sync_fd: &std::os::fd::OwnedFd| -> rustix::io::Result<()> {
		use rustix::event::{PollFd, PollFlags};
		let mut fds = [PollFd::new(sync_fd, PollFlags::IN)];
		rustix::event::poll(&mut fds, None)?;
		Ok(())
	};
	impl Drop for ShmSlot<'_> {
		fn drop(&mut self) {
			unsafe {
				let _ = rustix::mm::munmap(self.ptr, self.len);
			}
		}
	}
	struct PendingShm {
		sync_fd: std::os::fd::OwnedFd,
		byte_len: usize,
	}
	let mut shm_slots: [Option<ShmSlot>; 3] = [None, None, None];
	let mut shm_render_target: Option<(Arc<Image>, Arc<ImageView>)> = None;
	let mut shm_staging: Option<Subbuffer<[u8]>> = None;
	let mut pending_shm: Option<PendingShm> = None;
	let (primary_dev, render_dev, is_discrete) = {
		let p = physical_device.properties();
		(
			p.primary_major.zip(p.primary_minor).map(|(maj, min)| rustix::fs::makedev(maj as u32, min as u32)),
			p.render_major.zip(p.render_minor).map(|(maj, min)| rustix::fs::makedev(maj as u32, min as u32)),
			p.device_type == PhysicalDeviceType::DiscreteGpu,
		)
	};
	let mut compositor_same_gpu: Option<bool> = None;
	let mut scale_factor = 1;
	let mut configure_bounds = zero();
	let mut size = zero();
	let mut pointer_position = zero();
	let mut pointer_buttons = 0;
	let modifiers_state = Default::default();

	let timerfd = rustix::time::timerfd_create(rustix::time::TimerfdClockId::Realtime, rustix::time::TimerfdFlags::empty())?;
	let mut repeat: Vec<char> = Vec::new();
	let mut msec: u64 = 0;

	//let ref evdev = rustix::fs::open("/dev/input/event17", rustix::fs::OFlags::RDONLY, rustix::fs::Mode::empty()).ok();
	loop {
		let mut commands = AutoCommandBufferBuilder::primary(
			context.command_buffer_allocator.clone(),
			context.queue.queue_family_index(),
			CommandBufferUsage::OneTimeSubmit,
		)?;
		let mut need_paint = app.event(context, &mut commands, size, &mut EventContext { modifiers_state }, &Event::Idle).unwrap(); // determines whether to wait for events
		// could also trigger eventfd instead
		loop {
			let use_shm = compositor_same_gpu == Some(false) || (compositor_same_gpu.is_none() && is_discrete);
			let can_start_paint = window.can_paint
				&& window.done
				&& need_paint
				&& window.callback.is_none()
				&& if use_shm {
					pending_shm.is_none() && shm_slots[1].as_ref().is_none_or(|s| s.released)
				} else {
					dmabuf_slots[1].as_ref().is_none_or(|s| s.released)
				};
			let (events, timer_idx, shm_sync_idx) = {
				use rustix::event::{PollFd, PollFlags};
				let server = &*server.server.borrow();
				let mut fds = vec![PollFd::new(server, PollFlags::IN), PollFd::new(trigger, PollFlags::IN)];
				//if let Some(evdev) = evdev.as_ref() { fds.push(PollFd::new(evdev, PollFlags::IN)); }
				let timer_idx = if !repeat.is_empty() {
					use rustix::time::{Itimerspec, TimerfdTimerFlags, Timespec, timerfd_settime};
					timerfd_settime(
						&timerfd,
						TimerfdTimerFlags::ABSTIME,
						&Itimerspec {
							it_interval: Timespec { tv_sec: 0, tv_nsec: 0 },
							it_value: Timespec { tv_sec: (msec / 1000) as i64, tv_nsec: ((msec % 1000) * 1000000) as i64 },
						},
					)?;
					fds.push(PollFd::new(&timerfd, PollFlags::IN));
					Some(fds.len() - 1)
				} else {
					None
				};
				let shm_sync_idx = if let Some(pending) = pending_shm.as_ref() {
					fds.push(PollFd::new(&pending.sync_fd, PollFlags::IN));
					Some(fds.len() - 1)
				} else {
					None
				};
				let zero = default();
				rustix::event::poll(&mut fds, if can_start_paint { Some(&zero) } else { None }).unwrap();
				(fds.iter().map(|fd| fd.revents().contains(PollFlags::IN)).collect::<Box<_>>(), timer_idx, shm_sync_idx)
			};
			if events[0] {
				if let Some((Message { id, opcode, .. }, _any_fd)) = message(&*server.server.borrow()) {
					macro_rules! types { ($($t:ident),*) => {{ use Type::*; [$($t),*] }} }
					use Arg::*;
					if id == registry.id && opcode == registry::global {
						server.args(types![UInt, String, UInt]);
					} else if id == display.id && opcode == display::error {
						let [UInt(id), UInt(code), String(message)] = server.args(types![UInt, UInt, String]) else { unreachable!() };
						panic!("{id} {code} {message} {:?}", server.names.lock());
					} else if id == display.id && opcode == display::delete_id {
						let [UInt(id)] = server.args(types![UInt]) else { unreachable!() };
						if window.callback.as_ref().is_some_and(|callback| id == callback.id) {
							window.done = true; // O_o
							window.callback = None;
							if server.last_id.load(std::sync::atomic::Ordering::SeqCst) == id + 1 {
								server.last_id.store(id, std::sync::atomic::Ordering::SeqCst);
							}
						}
					} else if id == dmabuf.id && opcode == dmabuf::format {
						let [UInt(_)] = server.args(types![UInt]) else { unreachable!() };
					} else if id == dmabuf.id && opcode == dmabuf::modifier {
						let [UInt(_)] = server.args(types![UInt]) else { unreachable!() };
					} else if id == shm.id && opcode == shm::format {
						let [UInt(_)] = server.args(types![UInt]) else { unreachable!() };
					} else if id == seat.id && opcode == seat::capabilities {
						server.args(types![UInt]);
					} else if id == seat.id && opcode == seat::name {
						server.args(types![String]);
					} else if id == output.id && opcode == output::geometry {
						server.args(types![UInt, UInt, UInt, UInt, UInt, String, String, UInt]);
					} else if id == output.id && opcode == output::mode {
						let [_, UInt(x), UInt(y), _] = server.args(types![UInt, UInt, UInt, UInt]) else { unreachable!() };
						configure_bounds = xy { x, y };
					} else if id == output.id && opcode == output::scale {
						server.args(types![UInt]);
					} else if id == output.id && opcode == output::name {
						server.args(types![String]);
					} else if id == output.id && opcode == output::description {
						server.args(types![String]);
					} else if id == output.id && opcode == output::done {
					} else if id == feedback.id && opcode == dmabuf::feedback::done {
					} else if id == feedback.id && opcode == dmabuf::feedback::format_table {
						server.args(types![UInt]);
						//assert!(_any_fd.is_some());
					} else if id == feedback.id && opcode == dmabuf::feedback::main_device {
						let [Array(dev)] = server.args(types![Array]) else { unreachable!() };
						if let Ok(bytes) = <[u8; 8]>::try_from(&dev[..]) {
							let dev_id = u64::from_ne_bytes(bytes);
							compositor_same_gpu = Some(Some(dev_id) == primary_dev || Some(dev_id) == render_dev);
						}
					} else if id == feedback.id && opcode == dmabuf::feedback::tranche_target_device {
						let [Array(_dev)] = server.args(types![Array]) else { unreachable!() };
						// FIXME: use to select Vulkan physical device
						//drm = Some(DRM::new(u64::from_ne_bytes(dev[..].try_into().unwrap())));
					} else if id == feedback.id && opcode == dmabuf::feedback::tranche_done {
					} else if id == feedback.id && opcode == dmabuf::feedback::tranche_formats {
						server.args(types![Array]);
					} else if id == feedback.id && opcode == dmabuf::feedback::tranche_flags {
						server.args(types![UInt]);
					} else if id == window.toplevel.id && opcode == toplevel::close {
						return Ok(());
					} else if id == window.toplevel.id && opcode == toplevel::wm_capabilities {
						let [Array(_)] = server.args(types![Array]) else { unreachable!() };
					} else if id == window.toplevel.id && opcode == toplevel::configure_bounds {
						let [UInt(_width), UInt(_height)] = server.args(types![UInt, UInt]) else { unreachable!() };
					} else if id == window.toplevel.id && opcode == toplevel::configure {
						let [UInt(x), UInt(y), Array(_)] = server.args(types![UInt, UInt, Array]) else { unreachable!() };
						size = xy { x: x * scale_factor, y: y * scale_factor };
						if size.x == 0 || size.y == 0 {
							assert!(configure_bounds.x > 0 && configure_bounds.y > 0);
							let app_size = app.size(configure_bounds).map(|x| x.next_multiple_of(scale_factor));
							size = xy { x: if size.x > 0 { size.x } else { app_size.x }, y: if size.y > 0 { size.y } else { app_size.y } };
						}
						assert!(size.x > 0 && size.y > 0, "{:?}", xy { x: x * scale_factor, y: y * scale_factor });
					} else if id == window.xdg_surface.id && opcode == xdg_surface::configure {
						let [UInt(serial)] = server.args(types![UInt]) else { unreachable!() };
						window.xdg_surface.ack_configure(serial);
						window.can_paint = true;
						need_paint = true;
					} else if id == window.surface.id && opcode == surface::enter {
						let [UInt(_output)] = server.args(types![UInt]) else { unreachable!() };
					} else if id == window.surface.id && opcode == surface::leave {
						let [UInt(_output)] = server.args(types![UInt]) else { unreachable!() };
					} else if id == window.surface.id && opcode == surface::preferred_buffer_scale {
						let [UInt(factor)] = server.args(types![UInt]) else { unreachable!() };
						scale_factor = factor;
						window.surface.set_buffer_scale(scale_factor);
					} else if opcode == buffer::release
						&& dmabuf_slots.iter_mut().flatten().any(|s| {
							if s.buffer.id == id {
								s.released = true;
								true
							} else {
								false
							}
						})
					{
					} else if opcode == buffer::release
						&& shm_slots.iter_mut().flatten().any(|s| {
							if s.buffer.id == id {
								s.released = true;
								true
							} else {
								false
							}
						})
					{
					} else if id == pointer.id && opcode == pointer::enter {
						let [UInt(_), _, Int(x), Int(y)] = server.args(types![UInt, UInt, Int, Int]) else { unreachable!() };
						pointer_position = xy { x: (x * scale_factor as i32) >> 8, y: (y * scale_factor as i32) >> 8 };
					} else if id == pointer.id && opcode == pointer::leave {
						server.args(types![UInt, UInt]);
						pointer_buttons = 0;
					} else if id == pointer.id && opcode == pointer::motion {
						let [_, Int(x), Int(y)] = server.args(types![UInt, Int, Int]) else { unreachable!() };
						pointer_position = xy { x: (x * scale_factor as i32) >> 8, y: (y * scale_factor as i32) >> 8 };
						need_paint |= app.event(
							context,
							&mut commands,
							size,
							&mut EventContext { modifiers_state },
							&Event::Motion { position: pointer_position, buttons: pointer_buttons },
						)?;
					} else if id == pointer.id && opcode == pointer::button {
						let [_, _, UInt(button), UInt(state)] = server.args(types![UInt, UInt, UInt, UInt]) else { unreachable!() };
						let button = button.saturating_sub(0x110) as u8;
						if state != 0 {
							pointer_buttons |= 1 << button;
						} else {
							pointer_buttons &= !(1 << button);
						}
						need_paint |= app.event(
							context,
							&mut commands,
							size,
							&mut EventContext { modifiers_state },
							&Event::Button { position: pointer_position, button, state: state as u8 },
						)?;
					} else if id == pointer.id && opcode == pointer::axis {
						let [_, UInt(axis), Int(value)] = server.args(types![UInt, UInt, Int]) else { unreachable!() };
						if axis == 0 && value != 0 {
							let delta = if (value >> 8) != 0 { value >> 8 } else { value.signum() };
							need_paint |= app.event(context, &mut commands, size, &mut EventContext { modifiers_state }, &Event::Scroll(delta))?;
						}
					} else if id == pointer.id && opcode == pointer::frame {
						server.args([]);
					} else if id == pointer.id && opcode == pointer::axis_source {
						server.args(types![UInt]);
					} else if id == pointer.id && opcode == pointer::axis_stop {
						server.args(types![UInt, UInt]);
					} else if id == pointer.id && opcode == pointer::axis_value120 {
						server.args(types![UInt, UInt]);
					} else if id == pointer.id && opcode == pointer::axis_relative_direction {
						server.args(types![UInt, UInt]);
					} else if id == keyboard.id && opcode == keyboard::keymap {
						server.args(types![UInt, UInt]);
					} else if id == keyboard.id && opcode == keyboard::repeat_info {
						server.args(types![UInt, UInt]);
					} else if id == keyboard.id && opcode == keyboard::modifiers {
						let [_, UInt(_), _, _, _] = server.args(types![UInt, UInt, UInt, UInt, UInt]) else { unreachable!() };
					} else if id == keyboard.id && opcode == keyboard::enter {
						server.args(types![UInt, UInt, Array]);
					} else if id == keyboard.id && opcode == keyboard::leave {
						server.args(types![UInt, UInt]);
					} else if id == wm_base.id && opcode == wm_base::ping {
						let [UInt(serial)] = server.args(types![UInt]) else { unreachable!() };
						wm_base.pong(serial);
					} else if id == keyboard.id && opcode == keyboard::key {
						let [_serial, UInt(_key_time), UInt(key), UInt(state)] = server.args(types![UInt, UInt, UInt, UInt]) else { unreachable!() };
						if key == 1 {
							return Ok(());
						}
						#[allow(non_upper_case_globals)]
						const usb_hid_usage_table: [char; 126] = [
							'\0', '⎋', '1', '2', '3', '4', '5', '6', '7', '8', '9', '0', '-', '=', '⌫', '\t', 'q', 'w', 'e', 'r', 't', 'y', 'u', 'i',
							'o', 'p', '{', '}', '\n', '⌃', 'a', 's', 'd', 'f', 'g', 'h', 'j', 'k', 'l', ';', '\'', '`', '⇧', '\\', 'z', 'x', 'c',
							'v', 'b', 'n', 'm', ',', '.', '/', '⇧', '\0', '⎇', ' ', '⇪', '\u{F701}', '\u{F702}', '\u{F703}', '\u{F704}', '\u{F705}',
							'\u{F706}', '\u{F707}', '\u{F708}', '\u{F709}', '\u{F70A}', '\0', '\0', '\0', '\0', '\0', '\0', '\0', '\0', '\0', '\0',
							'\0', '\0', '\0', '\0', '\0', '\0', '\0', '\0', '\0', '\0', '\u{F70B}', '\u{F70C}', '\0', '\0', '\0', '\0', '\0', '\0',
							'\0', '\0', '⎙', '⎄', ' ', '⇤', '↑', '⇞', '←', '→', '⇥', '↓', '⇟', '⎀', '⌦', '\u{F701}', '🔇', '🕩', '🕪', '⏻', '=', '±',
							'⏯', '🔎', ',', '\0', '\0', '¥', '⌘',
						];
						let Some(&key) = usb_hid_usage_table.get(key as usize) else { continue; };
						if state > 0 {
							need_paint |= app.event(context, &mut commands, size, &mut EventContext { modifiers_state }, &Event::Key(key))?;
							let rustix::time::Timespec { tv_sec, tv_nsec } = rustix::time::clock_gettime(rustix::time::ClockId::Realtime);
							msec = (tv_sec as u64 * 1000 + tv_nsec as u64 / 1000000) + 150;
							if !repeat.contains(&key) {
								repeat.push(key);
							}
						} else {
							repeat.retain(|&k| k != key);
							need_paint |= app.event(context, &mut commands, size, &mut EventContext { modifiers_state }, &Event::KeyRelease(key))?;
						}
					} else if window.callback.as_ref().is_some_and(|callback| id == callback.id) && opcode == callback::done {
						let [UInt(_timestamp_ms)] = server.args(types![UInt]) else { unreachable!() };
						window.done = true;
					} else if id == window.surface.id && opcode == surface::enter {
						let [UInt(_output)] = server.args(types![UInt]) else { unreachable!() };
					} else if id == window.surface.id && opcode == surface::leave {
						let [UInt(_output)] = server.args(types![UInt]) else { unreachable!() };
					} else if id == window.surface.id && opcode == toplevel::close {
						return Ok(());
					} else {
						use itertools::Itertools;
						println!(
							"! {id:?}:{opcode:?} {:?}",
							server.names.lock().unwrap().iter().format_with(" ", |(id, name), f| f(&format_args!("{id}:{name}")))
						);
						assert!(server.names.lock().unwrap().iter().any(|&(known, _)| known == id));
					}
					//print!("{id:?}:{opcode:?} ");
				} else {
					println!("No messages :(");
				}
			} else {
				if events[1] {
					let trigger_count = {
						let mut buf = [0; 8];
						assert!(rustix::io::read(&trigger, &mut buf)? == buf.len());
						u64::from_ne_bytes(buf)
					};
					assert!(trigger_count < 38);
					need_paint |= app.event(context, &mut commands, size, &mut EventContext { modifiers_state }, &Event::Trigger).unwrap();
					continue;
				}
				/*if let Some(evdev) = evdev.as_ref() && events[2] {
					#[repr(C)] #[derive(Clone, Copy, Debug)] struct timeval { sec: i64, usec: i64 }
					#[repr(C)] #[derive(Clone, Copy, Debug)] struct input_event { time: timeval, r#type: u16, code: u16, value: i32 }
					unsafe impl bytemuck::Zeroable for input_event {}
					unsafe impl bytemuck::Pod for input_event {}
					let mut buffer = [0; std::mem::size_of::<input_event>()];
					assert_eq!(rustix::io::read(&evdev, &mut buffer).unwrap(), buffer.len());
					 let input_event{r#type, code, value, ..} = *bytemuck::from_bytes(&buffer);
					const SYN : u16 = 0; const KEY : u16 = 1; /*const REL : u16 = 2;*/ const ABS : u16 = 3;
					let key = match r#type {
						SYN => None,
						KEY =>  {
							const LB : u16 = 310; const RB : u16 = 311;
							match code {
								LB => Some(('l', value > 0)),
								RB => Some(('r', value > 0)),
								_ => {println!("{code}"); None}
							}
						},
						ABS => {
							const X : u16 = 0; const Y : u16 = 1; const Z: u16 = 2; const RZ : u16 = 5; const DX : u16 = 16; const DY : u16 = 17;
							let key = |threshold:i32|
								if value < -threshold { match code {X|DX => Some(('←', true)), Y|DY => Some(('↑', true)),_=>None} }
								else if value > threshold { match code {X|DX => Some(('→', true)), Y|DY => Some(('↓', true)),_=>None} }
								else { match code { X|DX => Some(('↔', false)), Y|DY => Some(('↕', false)), _ => None} };
							match code {
								DX|DY => key(0),
								X|Y => key(4096),
								Z|RZ => {
									need_paint |= app.event(context, &mut commands, size, &mut EventContext{modifiers_state}, &match code {
										Z => Event::PadTrigger('←', value),
										RZ => Event::PadTrigger('→', value),
										_ => unreachable!()
									})?;
									None
								},
								_ => None
							}
						}
						_ => {println!("{type}"); None } //unreachable!("{type}")
					};
					let Some((key, pressed)) = key else { continue; };
					if pressed {
						if repeat.contains(&key) { continue; } // Prevent analog stick moves to repeat quickly, wait for timed repeat instead
						if !repeat.contains(&key) { repeat.push(key); }
						need_paint |= app.event(context, &mut commands, size, &mut EventContext{modifiers_state}, &Event::Key(key))?;
						let rustix::time::Timespec{tv_sec,tv_nsec} = rustix::time::clock_gettime(rustix::time::ClockId::Realtime);
						msec = (tv_sec as u64*1000+tv_nsec as u64/1000000)+150;
					} else {
						if key == '↔' { repeat.retain(|&key| key != '←' && key != '→'); }
						else if key == '↕' { repeat.retain(|&key| key != '↑' && key != '↓'); }
						else { repeat.retain(|&k| k != key); }
					}
					continue;
				}*/
				if shm_sync_idx.is_some_and(|i| events[i]) {
					let PendingShm { sync_fd: _, byte_len } = pending_shm.take().unwrap();
					let slot = shm_slots[0].as_mut().unwrap();
					slot.cmd = None;
					{
						let src = shm_staging.as_ref().unwrap().read()?;
						let dst = unsafe { core::slice::from_raw_parts_mut(slot.ptr.cast::<u8>(), byte_len) };
						dst.copy_from_slice(&src);
					}
					window.surface.attach(&slot.buffer, 0, 0);
					window.surface.damage_buffer(0, 0, slot.extent[0], slot.extent[1]);
					window.done = false;
					let callback = window.callback.get_or_insert_with(|| server.new("callback"));
					window.surface.frame(&callback);
					slot.released = false;
					window.surface.commit();
					continue;
				}
				if timer_idx.is_some_and(|i| events[i]) {
					for &key in &repeat {
						need_paint |= app.event(
							context,
							&mut commands,
							size,
							&mut EventContext { /*toplevel: &window.toplevel,*/ modifiers_state /*cursor*/ },
							&Event::Key(key),
						)?;
					}
					msec += 16;
					continue;
				}
				break;
			}
		} // event loop
		let use_shm = compositor_same_gpu == Some(false) || (compositor_same_gpu.is_none() && is_discrete);
		if need_paint
			&& size.x > 0
			&& size.y > 0
			&& window.callback.is_none()
			&& if use_shm {
				pending_shm.is_none() && shm_slots[1].as_ref().is_none_or(|s| s.released)
			} else {
				dmabuf_slots[1].as_ref().is_none_or(|s| s.released)
			} {
			let extent = [size.x, size.y, 1];
			if use_shm {
				if shm_render_target.as_ref().is_some_and(|(img, _)| img.extent() != extent) {
					shm_render_target = None;
				}
				let (render_image, target) = shm_render_target.get_or_insert_with(|| {
					let image = Image::new(
						&context.memory_allocator,
						&ImageCreateInfo { format, extent, usage: ImageUsage::COLOR_ATTACHMENT | ImageUsage::TRANSFER_SRC, ..default() },
						&default(),
					)
					.unwrap();
					let view = ImageView::new_default(&image).unwrap();
					(image, view)
				});
				let byte_len = (size.x as usize) * (size.y as usize) * 4;
				if shm_staging.as_ref().is_some_and(|b| b.len() != byte_len as u64) {
					shm_staging = None;
				}
				let staging = shm_staging.get_or_insert_with(|| {
					VkBuffer::new_slice::<u8>(
						&context.memory_allocator,
						&BufferCreateInfo { usage: BufferUsage::TRANSFER_DST, ..default() },
						&AllocationCreateInfo {
							memory_type_filter: MemoryTypeFilter::PREFER_HOST | MemoryTypeFilter::HOST_RANDOM_ACCESS,
							..default()
						},
						byte_len as u64,
					)
					.unwrap()
				});

				shm_slots.rotate_left(1);
				if shm_slots[0].as_ref().is_some_and(|s| s.extent != extent) {
					shm_slots[0] = None;
				}
				let slot = shm_slots[0].get_or_insert_with(|| {
					let fd = rustix::fs::memfd_create("ui-shm", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
					rustix::fs::ftruncate(&fd, byte_len as u64).unwrap();
					let ptr = unsafe {
						rustix::mm::mmap(
							core::ptr::null_mut(),
							byte_len,
							rustix::mm::ProtFlags::READ | rustix::mm::ProtFlags::WRITE,
							rustix::mm::MapFlags::SHARED,
							&fd,
							0,
						)
						.unwrap()
					};
					let mut pool = server.new("shm_pool");
					shm.create_pool(&mut pool, &fd, byte_len);
					let mut buffer = server.new("buffer");
					pool.create_buffer(&mut buffer, 0, size.x, size.y, size.x * 4, shm::pool::Format::xrgb8888);
					let fence = Arc::new(
						Fence::new(&context.device, &FenceCreateInfo { export_handle_types: ExternalFenceHandleTypes::SYNC_FD, ..default() })
							.unwrap(),
					);
					ShmSlot { _fd: fd, ptr, len: byte_len, extent, _pool: pool, buffer, fence, cmd: None, released: true }
				});
				slot.cmd = None;

				crate::time!(app.paint(&context, &mut commands, target.clone(), size, zero()))?;
				commands.copy_image_to_buffer(CopyImageToBufferInfo::new(render_image.clone(), staging.clone()))?;
				let cmd = commands.build()?;
				let sync_fd = submit_with_sync_fd(&cmd, &slot.fence)?;
				slot.cmd = Some(cmd);
				pending_shm = Some(PendingShm { sync_fd, byte_len });
			} else {
				dmabuf_slots.rotate_left(1);
				if dmabuf_slots[0].as_ref().is_some_and(|s| s.image.extent() != extent) {
					if let Some(mut slot) = dmabuf_slots[0].take()
						&& let Some((_cmd, sync_fd)) = slot.in_flight.take()
					{
						wait_sync_fd(&sync_fd)?;
					}
				}
				let slot = dmabuf_slots[0].get_or_insert_with(|| {
					let image = Image::new(
						&dmabuf_memory_allocator,
						&ImageCreateInfo {
							format,
							extent,
							usage: if linear_dmabuf_color_attachment { ImageUsage::COLOR_ATTACHMENT } else { ImageUsage::TRANSFER_DST },
							tiling: ImageTiling::DrmFormatModifier,
							drm_format_modifiers: &[0],
							external_memory_handle_types: ExternalMemoryHandleTypes::DMA_BUF,
							..default()
						},
						&AllocationCreateInfo { allocate_preference: MemoryAllocatePreference::AlwaysAllocate, ..default() },
					)
					.unwrap();
					let ImageMemory::Normal(resource_memory) = image.memory() else { unreachable!() };
					let ref resource_memory = resource_memory[0];
					let device_memory = resource_memory.device_memory();
					use rustix::fd::FromRawFd;
					let dmabuf_fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(device_memory.export_fd(ExternalMemoryHandleType::DmaBuf).unwrap()) };
					let layout = image.subresource_layout(ImageAspect::MemoryPlane0, 0, 0);
					let pitch = layout.row_pitch as u32;
					let modifiers = 0u64;
					let ref mut params: dmabuf::Params = server.new("params");
					dmabuf.create_params(params);
					params.add(
						dmabuf_fd.try_clone().unwrap(),
						0,
						(resource_memory.offset() + layout.offset) as u32,
						pitch,
						(modifiers >> 32) as u32,
						modifiers as u32,
					);
					let format = drm_fourcc::DrmFourcc::Xrgb8888;
					let mut buffer = server.new("buffer");
					params.create_immed(&mut buffer, size.x, size.y, format as u32, 0);
					let fence = Arc::new(
						Fence::new(&context.device, &FenceCreateInfo { export_handle_types: ExternalFenceHandleTypes::SYNC_FD, ..default() })
							.unwrap(),
					);
					DmabufSlot { image, dmabuf_fd, buffer, render_target: None, fence, in_flight: None, released: true }
				});
				if let Some((_cmd, sync_fd)) = slot.in_flight.take() {
					wait_sync_fd(&sync_fd)?;
				}

				if linear_dmabuf_color_attachment {
					let target = ImageView::new_default(&slot.image)?;
					crate::time!(app.paint(&context, &mut commands, target, size, zero()))?;
				} else {
					let (render_image, target) = slot.render_target.get_or_insert_with(|| {
						let image = Image::new(
							&context.memory_allocator,
							&ImageCreateInfo { format, extent, usage: ImageUsage::COLOR_ATTACHMENT | ImageUsage::TRANSFER_SRC, ..default() },
							&default(),
						)
						.unwrap();
						let view = ImageView::new_default(&image).unwrap();
						(image, view)
					});

					crate::time!(app.paint(&context, &mut commands, target.clone(), size, zero()))?;
					commands.copy_image(CopyImageInfo::new(render_image.clone(), slot.image.clone()))?;
				}
				let cmd = commands.build()?;
				let sync_fd = submit_with_sync_fd(&cmd, &slot.fence)?;

				if let Err(err) = import_sync_file(&slot.dmabuf_fd, &sync_fd) {
					if matches!(err, rustix::io::Errno::NOTTY | rustix::io::Errno::INVAL) {
						wait_sync_fd(&sync_fd)?;
					} else {
						return Err(err.into());
					}
				}
				slot.in_flight = Some((cmd, sync_fd));
				window.surface.attach(&slot.buffer, 0, 0);
				window.surface.damage_buffer(0, 0, size.x, size.y);
				window.done = false;
				let callback = window.callback.get_or_insert_with(|| server.new("callback"));
				window.surface.frame(&callback);
				slot.released = false;
				window.surface.commit();
			}
		}
	} // {idle; event; draw;} loop
}
