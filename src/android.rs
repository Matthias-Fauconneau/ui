use {
	crate::{
		Event, EventContext, GpuPreference, Result, Widget, new_trigger,
		vulkan::{Commands, Context, default},
	},
	android_activity::{
		AndroidApp, InputStatus, MainEvent, PollEvent,
		input::{InputEvent, KeyAction, Keycode, MotionAction},
	},
	std::{
		sync::{
			Arc,
			atomic::{AtomicBool, Ordering},
		},
		time::Duration,
	},
	vector::{num::zero, xy},
	vulkano::{
		Validated, VulkanError, VulkanLibrary,
		command_buffer::{
			AutoCommandBufferBuilder, CommandBufferUsage, PrimaryCommandBufferAbstract, allocator::StandardCommandBufferAllocator,
		},
		descriptor_set::allocator::StandardDescriptorSetAllocator,
		device::{Device, DeviceCreateInfo, DeviceExtensions, DeviceFeatures, QueueCreateInfo, QueueFlags},
		format::Format,
		image::{Image, ImageUsage, view::ImageView},
		instance::{Instance, InstanceCreateInfo, InstanceExtensions},
		memory::allocator::StandardMemoryAllocator,
		swapchain::{PresentMode, Surface, Swapchain, SwapchainCreateInfo, SwapchainPresentInfo, acquire_next_image},
		sync::{self, future::GpuFuture},
	},
};

struct SwapchainState {
	_surface: Arc<Surface>,
	swapchain: Arc<Swapchain>,
	views: Vec<Arc<ImageView>>,
	extent: [u32; 2],
	dirty: bool,
}

fn pick_surface_format(formats: &[(Format, vulkano::swapchain::ColorSpace)]) -> Format {
	for preferred in [Format::R8G8B8A8_SRGB, Format::B8G8R8A8_SRGB] {
		if formats.iter().any(|(format, _)| *format == preferred) {
			return preferred;
		}
	}
	formats[0].0
}

fn create_swapchain_and_views(
	context: &Context, surface: &Arc<Surface>, width: u32, height: u32, format: Format, previous: Option<&Arc<Swapchain>>,
) -> Result<(Arc<Swapchain>, Vec<Arc<ImageView>>, [u32; 2])> {
	let physical_device = context.device.physical_device();
	let capabilities = physical_device.surface_capabilities(surface, &default())?;
	let composite_alpha = capabilities.supported_composite_alpha.into_iter().next().ok_or("no supported composite alpha mode")?;
	let extent = [width.max(1), height.max(1)];
	let min_image_count = capabilities.min_image_count.max(2);
	let image_count = match capabilities.max_image_count {
		Some(max_image_count) if max_image_count > 0 => min_image_count.min(max_image_count),
		_ => min_image_count,
	};
	let create_info = SwapchainCreateInfo {
		min_image_count: image_count,
		image_format: format,
		image_extent: extent,
		image_usage: ImageUsage::COLOR_ATTACHMENT | ImageUsage::TRANSFER_DST,
		composite_alpha,
		present_mode: PresentMode::Fifo,
		..default()
	};
	let (swapchain, images): (Arc<Swapchain>, Vec<Arc<Image>>) = match previous {
		Some(old) => old.recreate(&create_info)?,
		None => Swapchain::new(&context.device, surface, &create_info)?,
	};
	let views = images.into_iter().map(|image| ImageView::new_default(&image).map_err(Into::into)).collect::<Result<Vec<_>>>()?;
	Ok((swapchain, views, extent))
}

fn select_device_and_context(
	instance: &Arc<Instance>, surface: &Arc<Surface>, gpu: GpuPreference,
) -> Result<(Context, Format)> {
	let device_extensions = DeviceExtensions { khr_swapchain: true, ..default() };
	let mut candidates: Vec<_> = instance
		.enumerate_physical_devices()?
		.into_iter()
		.filter_map(|physical_device| {
			if !physical_device.supported_extensions().contains(&device_extensions) {
				return None;
			}
			let queue_family_index = physical_device
				.queue_family_properties()
				.iter()
				.enumerate()
				.position(|(index, queue)| {
					queue.queue_flags.intersects(QueueFlags::GRAPHICS)
						&& physical_device.surface_support(index as u32, surface).unwrap_or(false)
				})?;
			let priority = gpu.priority(physical_device.properties().device_type).unwrap_or(2);
			Some((priority, physical_device, queue_family_index as u32))
		})
		.collect();
	candidates.sort_by_key(|(priority, _, _)| *priority);
	let (_, physical_device, queue_family_index) = candidates.into_iter().next().ok_or("no suitable Vulkan physical device found")?;

	let supported = physical_device.supported_features();
	let enabled_features = DeviceFeatures {
		dynamic_rendering: supported.dynamic_rendering,
		dynamic_rendering_unused_attachments: supported.dynamic_rendering_unused_attachments,
		multi_draw_indirect: supported.multi_draw_indirect,
		draw_indirect_first_instance: supported.draw_indirect_first_instance,
		shader_int64: supported.shader_int64,
		shader_buffer_int64_atomics: supported.shader_buffer_int64_atomics,
		fill_mode_non_solid: supported.fill_mode_non_solid,
		runtime_descriptor_array: supported.runtime_descriptor_array,
		shader_sampled_image_array_non_uniform_indexing: supported.shader_sampled_image_array_non_uniform_indexing,
		descriptor_binding_partially_bound: supported.descriptor_binding_partially_bound,
		descriptor_binding_sampled_image_update_after_bind: supported.descriptor_binding_sampled_image_update_after_bind,
		descriptor_binding_update_unused_while_pending: supported.descriptor_binding_update_unused_while_pending,
		..default()
	};
	let mut enabled_extensions = device_extensions;
	if supported.dynamic_rendering_unused_attachments
		&& physical_device.supported_extensions().ext_dynamic_rendering_unused_attachments
	{
		enabled_extensions.ext_dynamic_rendering_unused_attachments = true;
	}

	let format = pick_surface_format(&physical_device.surface_formats(surface, &default())?);
	let (device, queues) = Device::new(
		&physical_device,
		&DeviceCreateInfo {
			enabled_extensions: &enabled_extensions,
			queue_create_infos: &[QueueCreateInfo { queue_family_index, ..default() }],
			enabled_features: &enabled_features,
			..default()
		},
	)?;
	let [queue] = queues.try_into().unwrap();
	let context = Context {
		memory_allocator: Arc::new(StandardMemoryAllocator::new(&device, &default())),
		command_buffer_allocator: Arc::new(StandardCommandBufferAllocator::new(&device, &default())),
		descriptor_set_allocator: Arc::new(StandardDescriptorSetAllocator::new(&device, &default())),
		device,
		queue,
		format,
	};
	Ok((context, format))
}

fn drain_trigger(trigger: impl std::os::fd::AsFd) -> bool {
	use rustix::event::{PollFd, PollFlags};
	let mut fds = [PollFd::new(&trigger, PollFlags::IN)];
	let zero_timeout = rustix::time::Timespec { tv_sec: 0, tv_nsec: 0 };
	if rustix::event::poll(&mut fds, Some(&zero_timeout)).is_ok() && fds[0].revents().contains(PollFlags::IN) {
		let mut buffer = [0u8; 8];
		let _ = rustix::io::read(&trigger, &mut buffer);
		true
	} else {
		false
	}
}

static ANDROID_APP: std::sync::OnceLock<AndroidApp> = std::sync::OnceLock::new();

pub fn show_soft_input(show_implicit: bool) {
	if let Some(app) = ANDROID_APP.get() {
		app.show_soft_input(show_implicit);
	}
}

pub fn hide_soft_input(hide_implicit_only: bool) {
	if let Some(app) = ANDROID_APP.get() {
		app.hide_soft_input(hide_implicit_only);
	}
}

fn keycode_to_char(code: Keycode, shift: bool) -> Option<char> {
	Some(match code {
		Keycode::A => if shift { 'A' } else { 'a' },
		Keycode::B => if shift { 'B' } else { 'b' },
		Keycode::C => if shift { 'C' } else { 'c' },
		Keycode::D => if shift { 'D' } else { 'd' },
		Keycode::E => if shift { 'E' } else { 'e' },
		Keycode::F => if shift { 'F' } else { 'f' },
		Keycode::G => if shift { 'G' } else { 'g' },
		Keycode::H => if shift { 'H' } else { 'h' },
		Keycode::I => if shift { 'I' } else { 'i' },
		Keycode::J => if shift { 'J' } else { 'j' },
		Keycode::K => if shift { 'K' } else { 'k' },
		Keycode::L => if shift { 'L' } else { 'l' },
		Keycode::M => if shift { 'M' } else { 'm' },
		Keycode::N => if shift { 'N' } else { 'n' },
		Keycode::O => if shift { 'O' } else { 'o' },
		Keycode::P => if shift { 'P' } else { 'p' },
		Keycode::Q => if shift { 'Q' } else { 'q' },
		Keycode::R => if shift { 'R' } else { 'r' },
		Keycode::S => if shift { 'S' } else { 's' },
		Keycode::T => if shift { 'T' } else { 't' },
		Keycode::U => if shift { 'U' } else { 'u' },
		Keycode::V => if shift { 'V' } else { 'v' },
		Keycode::W => if shift { 'W' } else { 'w' },
		Keycode::X => if shift { 'X' } else { 'x' },
		Keycode::Y => if shift { 'Y' } else { 'y' },
		Keycode::Z => if shift { 'Z' } else { 'z' },
		Keycode::Keycode0 => if shift { ')' } else { '0' },
		Keycode::Keycode1 => if shift { '!' } else { '1' },
		Keycode::Keycode2 => if shift { '@' } else { '2' },
		Keycode::Keycode3 => if shift { '#' } else { '3' },
		Keycode::Keycode4 => if shift { '$' } else { '4' },
		Keycode::Keycode5 => if shift { '%' } else { '5' },
		Keycode::Keycode6 => if shift { '^' } else { '6' },
		Keycode::Keycode7 => if shift { '&' } else { '7' },
		Keycode::Keycode8 => if shift { '*' } else { '8' },
		Keycode::Keycode9 => if shift { '(' } else { '9' },
		Keycode::Space => ' ',
		Keycode::Enter | Keycode::NumpadEnter => '\n',
		Keycode::Del => '⌫',
		Keycode::Escape => '⎋',
		Keycode::Comma => if shift { '<' } else { ',' },
		Keycode::Period => if shift { '>' } else { '.' },
		Keycode::Minus => if shift { '_' } else { '-' },
		Keycode::Equals => if shift { '+' } else { '=' },
		Keycode::LeftBracket => if shift { '{' } else { '[' },
		Keycode::RightBracket => if shift { '}' } else { ']' },
		Keycode::Backslash => if shift { '|' } else { '\\' },
		Keycode::Semicolon => if shift { ':' } else { ';' },
		Keycode::Apostrophe => if shift { '"' } else { '\'' },
		Keycode::Slash => if shift { '?' } else { '/' },
		Keycode::Grave => if shift { '~' } else { '`' },
		_ => return None,
	})
}

pub fn run_android<'t>(
	android_app: AndroidApp, title: &str, app: Box<dyn std::ops::FnOnce(&Context, &mut Commands) -> Result<Box<dyn Widget + 't>> + 't>,
) -> Result {
	run_android_with_gpu(android_app, title, GpuPreference::Integrated, app)
}

pub fn run_android_with_gpu<'t>(
	android_app: AndroidApp, title: &str, gpu: GpuPreference,
	app: Box<dyn std::ops::FnOnce(&Context, &mut Commands) -> Result<Box<dyn Widget + 't>> + 't>,
) -> Result {
	run_android_with_trigger_and_gpu(android_app, new_trigger()?, title, gpu, app)
}

pub fn run_android_with_trigger<'t>(
	android_app: AndroidApp, trigger: impl std::os::fd::AsFd, title: &str,
	app: Box<dyn std::ops::FnOnce(&Context, &mut Commands) -> Result<Box<dyn Widget + 't>> + 't>,
) -> Result {
	run_android_with_trigger_and_gpu(android_app, trigger, title, GpuPreference::Integrated, app)
}

pub fn run_android_with_trigger_and_gpu<'t>(
	android_app: AndroidApp, trigger: impl std::os::fd::AsFd, _title: &str, gpu: GpuPreference,
	app: Box<dyn std::ops::FnOnce(&Context, &mut Commands) -> Result<Box<dyn Widget + 't>> + 't>,
) -> Result {
	let _ = ANDROID_APP.set(android_app.clone());
	let vulkan = unsafe { VulkanLibrary::new() }?;
	let enabled_extensions = InstanceExtensions { khr_surface: true, khr_android_surface: true, ..default() };
	let instance = Instance::new(&vulkan, &InstanceCreateInfo { enabled_extensions: &enabled_extensions, ..default() })?;

	let mut app_factory = Some(app);
	let mut context: Option<Context> = None;
	let mut surface_format = Format::R8G8B8A8_SRGB;
	let mut widget: Option<Box<dyn Widget + 't>> = None;
	let mut swapchain_state: Option<SwapchainState> = None;
	let mut previous_frame_end: Option<Box<dyn GpuFuture>> = None;

	let waker = android_app.create_waker();
	let trigger_pending = Arc::new(AtomicBool::new(false));
	let exit_bridge = Arc::new(AtomicBool::new(false));
	let bridge_trigger_fd = rustix::io::dup(&trigger)?;
	let bridge_pending = trigger_pending.clone();
	let bridge_exit = exit_bridge.clone();
	std::thread::spawn(move || {
		use rustix::event::{PollFd, PollFlags};
		loop {
			if bridge_exit.load(Ordering::Acquire) {
				break;
			}
			let mut fds = [PollFd::new(&bridge_trigger_fd, PollFlags::IN)];
			if rustix::event::poll(&mut fds, None).is_ok() && fds[0].revents().contains(PollFlags::IN) {
				let mut buffer = [0u8; 8];
				let _ = rustix::io::read(&bridge_trigger_fd, &mut buffer);
				if bridge_exit.load(Ordering::Acquire) {
					break;
				}
				bridge_pending.store(true, Ordering::Release);
				waker.wake();
			}
		}
	});

	let mut pointer_position = zero();
	let mut pointer_buttons: u32 = 0;
	let mut last_pinch_distance: Option<f32> = None;
	let modifiers_state = Default::default();
	let mut pending_events: Vec<Event> = Vec::new();
	let mut running = true;
	let mut keep_polling = false;

	while running {
		let timeout = if swapchain_state.is_some() && (keep_polling || !pending_events.is_empty()) {
			Some(Duration::ZERO)
		} else {
			None
		};
		let mut init_window = false;
		let mut terminate_window = false;
		let mut resized = false;

		android_app.poll_events(timeout, |event| match event {
			PollEvent::Main(MainEvent::InitWindow { .. }) => {
				init_window = true;
			}
			PollEvent::Main(MainEvent::TerminateWindow { .. }) => {
				terminate_window = true;
			}
			PollEvent::Main(MainEvent::WindowResized { .. }) => {
				resized = true;
			}
			PollEvent::Main(MainEvent::Resume { .. }) => {
				pending_events.push(Event::Stale);
			}
			PollEvent::Main(MainEvent::Destroy) => {
				running = false;
			}
			_ => {}
		});

		if terminate_window {
			previous_frame_end = None;
			swapchain_state = None;
			keep_polling = false;
		}
		if resized {
			if let Some(state) = swapchain_state.as_mut() {
				if let Some(native_window) = android_app.native_window() {
					let width = native_window.width().max(1) as u32;
					let height = native_window.height().max(1) as u32;
					if [width, height] != state.extent {
						state.dirty = true;
					}
				}
			}
		}

		if init_window {
			if let Some(native_window) = android_app.native_window() {
				let window = Arc::new(native_window);
				let width = window.width().max(1) as u32;
				let height = window.height().max(1) as u32;
				// SAFETY: `window` is passed as `object` so the ANativeWindow outlives the Surface.
				let surface = unsafe { Surface::from_android(&instance, window.ptr().as_ptr().cast(), Some(window.clone()))? };
				if context.is_none() {
					let (ctx, format) = select_device_and_context(&instance, &surface, gpu)?;
					surface_format = format;
					if let Some(factory) = app_factory.take() {
						let mut commands = AutoCommandBufferBuilder::primary(
							ctx.command_buffer_allocator.clone(),
							ctx.queue.queue_family_index(),
							CommandBufferUsage::OneTimeSubmit,
						)?;
						widget = Some(factory(&ctx, &mut commands)?);
						commands.build()?.execute(ctx.queue.clone())?.then_signal_fence_and_flush()?.wait(None)?;
					}
					context = Some(ctx);
				}
				let ctx = context.as_ref().unwrap();
				let (swapchain, views, extent) = create_swapchain_and_views(ctx, &surface, width, height, surface_format, None)?;
				swapchain_state = Some(SwapchainState { _surface: surface, swapchain, views, extent, dirty: false });
				previous_frame_end = Some(sync::now(ctx.device.clone()).boxed());
				pending_events.push(Event::Stale);
			}
		}

		if let Ok(mut input_iter) = android_app.input_events_iter() {
			while input_iter.next(|event| {
				if let InputEvent::MotionEvent(motion) = event {
					let action = motion.action();
					let pointer_count = motion.pointer_count();
					let mut max_touch_major = 0.0f32;
					for i in 0..pointer_count {
						let major = motion.pointer_at_index(i).touch_major();
						if major > max_touch_major {
							max_touch_major = major;
						}
					}
					// Only swallow true crowd touches (3+ fingers or a large palm press).
					// Normal thumb/angled-finger pinches can exceed 180px touch_major on high-DPI phones.
					if matches!(action, MotionAction::Down | MotionAction::PointerDown | MotionAction::Move)
						&& (pointer_count >= 3 || max_touch_major > 260.0)
					{
						last_pinch_distance = None;
						pointer_buttons = 0;
						pending_events.push(Event::CrowdTouch { pointer_count, max_touch_major });
						return InputStatus::Handled;
					}
					if pointer_count == 2 && matches!(action, MotionAction::PointerDown | MotionAction::Move) {
						let p0 = motion.pointer_at_index(0);
						let p1 = motion.pointer_at_index(1);
						let dx = p1.x() - p0.x();
						let dy = p1.y() - p0.y();
						let dist = (dx * dx + dy * dy).sqrt();
						let center = xy {
							x: ((p0.x() + p1.x()) * 0.5).round() as i32,
							y: ((p0.y() + p1.y()) * 0.5).round() as i32,
						};
						if let Some(prev) = last_pinch_distance
							&& prev > 10.0
							&& dist > 10.0
						{
							let scale = (dist / prev).clamp(0.25, 4.0);
							pending_events.push(Event::Pinch { scale, center });
						}
						last_pinch_distance = Some(dist);
						pointer_buttons = 0;
						return InputStatus::Handled;
					}
					let pointer_index = if matches!(action, MotionAction::PointerDown | MotionAction::PointerUp) {
						motion.pointer_index()
					} else {
						0
					};
					let pointer = motion.pointer_at_index(pointer_index);
					pointer_position = xy { x: pointer.x().round() as i32, y: pointer.y().round() as i32 };
					match action {
						MotionAction::Down => {
							last_pinch_distance = None;
							pointer_buttons = 1;
							pending_events.push(Event::Button { position: pointer_position, button: 0, state: 1 });
						}
						MotionAction::PointerUp => {
							last_pinch_distance = None;
						}
						MotionAction::Up | MotionAction::Cancel => {
							last_pinch_distance = None;
							pointer_buttons = 0;
							pending_events.push(Event::Button { position: pointer_position, button: 0, state: 0 });
						}
						MotionAction::Move => {
							if pointer_count == 1 {
								pending_events.push(Event::Motion { position: pointer_position, buttons: pointer_buttons });
							}
						}
						_ => {}
					}
					InputStatus::Handled
				} else if let InputEvent::KeyEvent(key) = event {
					let shift = key.meta_state().shift_on();
					if let Some(ch) = keycode_to_char(key.key_code(), shift) {
						match key.action() {
							KeyAction::Down => {
								pending_events.push(Event::Key(ch));
								InputStatus::Handled
							}
							KeyAction::Up => {
								pending_events.push(Event::KeyRelease(ch));
								InputStatus::Handled
							}
							_ => InputStatus::Unhandled,
						}
					} else {
						InputStatus::Unhandled
					}
				} else {
					InputStatus::Unhandled
				}
			}) {}
		}

		if trigger_pending.swap(false, Ordering::AcqRel) || drain_trigger(&trigger) {
			pending_events.push(Event::Trigger);
		}

		let (Some(ctx), Some(widget), Some(state)) = (context.as_ref(), widget.as_mut(), swapchain_state.as_mut()) else {
			continue;
		};

		if state.dirty {
			if let Some(native_window) = android_app.native_window() {
				let width = native_window.width().max(1) as u32;
				let height = native_window.height().max(1) as u32;
				let (swapchain, views, extent) =
					create_swapchain_and_views(ctx, &state._surface, width, height, surface_format, Some(&state.swapchain))?;
				state.swapchain = swapchain;
				state.views = views;
				state.extent = extent;
				state.dirty = false;
				pending_events.push(Event::Stale);
			}
		}

		let size = xy { x: state.extent[0], y: state.extent[1] };
		let mut commands = AutoCommandBufferBuilder::primary(
			ctx.command_buffer_allocator.clone(),
			ctx.queue.queue_family_index(),
			CommandBufferUsage::OneTimeSubmit,
		)?;
		let mut need_paint = widget.event(ctx, &mut commands, size, &mut EventContext { modifiers_state }, &Event::Idle)?;
		for event in pending_events.drain(..) {
			need_paint |= widget.event(ctx, &mut commands, size, &mut EventContext { modifiers_state }, &event)?;
		}

		keep_polling = need_paint;
		if !need_paint {
			let command_buffer = commands.build()?;
			let future = previous_frame_end
				.take()
				.unwrap_or_else(|| sync::now(ctx.device.clone()).boxed())
				.then_execute(ctx.queue.clone(), command_buffer)?
				.then_signal_fence_and_flush()?;
			previous_frame_end = Some(future.boxed());
			continue;
		}

		// Ensure the previous frame's GPU work has completed before reusing single-buffered
		// attachments (e.g. viewer's DepthStencilAttachment) or presenting after OutOfDate.
		if let Some(future) = previous_frame_end.take() {
			if future.queue().is_some() {
				future.then_signal_fence_and_flush()?.wait(None)?;
			}
		}
		previous_frame_end = Some(sync::now(ctx.device.clone()).boxed());

		let (image_index, suboptimal, acquire_future) = match acquire_next_image(state.swapchain.clone(), None) {
			Ok(result) => result,
			Err(Validated::Error(VulkanError::OutOfDate)) => {
				// Flush any GPU uploads recorded during widget.event(...) before recreating the swapchain.
				let command_buffer = commands.build()?;
				let future = previous_frame_end
					.take()
					.unwrap_or_else(|| sync::now(ctx.device.clone()).boxed())
					.then_execute(ctx.queue.clone(), command_buffer)?
					.then_signal_fence_and_flush()?;
				future.wait(None)?;
				previous_frame_end = Some(sync::now(ctx.device.clone()).boxed());
				state.dirty = true;
				continue;
			}
			Err(error) => return Err(error.into()),
		};
		if suboptimal {
			state.dirty = true;
		}

		let target = state.views[image_index as usize].clone();
		crate::time!(widget.paint(ctx, &mut commands, target, size, zero()))?;
		let command_buffer = commands.build()?;

		let future = previous_frame_end
			.take()
			.unwrap_or_else(|| sync::now(ctx.device.clone()).boxed())
			.join(acquire_future)
			.then_execute(ctx.queue.clone(), command_buffer)?
			.then_signal_semaphore()
			.then_swapchain_present(ctx.queue.clone(), SwapchainPresentInfo::new(state.swapchain.clone(), image_index))
			.then_signal_fence_and_flush();

		match future {
			Ok(future) => {
				previous_frame_end = Some(future.boxed());
			}
			Err(Validated::Error(VulkanError::OutOfDate)) => {
				state.dirty = true;
				previous_frame_end = Some(sync::now(ctx.device.clone()).boxed());
			}
			Err(error) => return Err(error.into()),
		}
	}

	exit_bridge.store(true, Ordering::Release);
	let _ = crate::trigger(&trigger);

	Ok(())
}
