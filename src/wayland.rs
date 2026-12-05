#![allow(non_camel_case_types, non_upper_case_globals, dead_code)]
use std::{boxed::Box, vec::Vec};

#[derive(Debug)]
pub(crate) enum Arg {
	UInt(u32),
	Int(i32),
	Array(Box<[u8]>),
	String(std::string::String),
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Message {
	pub(crate) id: u32,
	pub(crate) opcode: u16,
	size: u16,
}
unsafe impl bytemuck::Zeroable for Message {}
unsafe impl bytemuck::Pod for Message {}

fn recvmsg(fd: impl rustix::fd::AsFd, buffer: &mut [u8], ancillary: &mut rustix::net::RecvAncillaryBuffer) -> usize {
	let rustix::net::RecvMsg { bytes, .. } =
		rustix::net::recvmsg(fd, &mut [rustix::io::IoSliceMut::new(buffer)], ancillary, rustix::net::RecvFlags::empty()).unwrap();
	bytes
}

#[track_caller]
fn read(fd: impl rustix::fd::AsFd, buffer: &mut [u8]) -> usize {
	let mut ancillary = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
	let mut ancillary = rustix::net::RecvAncillaryBuffer::new(&mut ancillary);
	let rustix::net::RecvMsg { bytes, .. } =
		rustix::net::recvmsg(fd, &mut [rustix::io::IoSliceMut::new(buffer)], &mut ancillary, rustix::net::RecvFlags::empty()).unwrap();
	assert!(ancillary.drain().next().is_none());
	bytes
}

pub(crate) fn message(fd: impl rustix::fd::AsFd) -> Option<(Message, Option<rustix::fd::OwnedFd>)> {
	let mut ancillary = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
	let mut ancillary = rustix::net::RecvAncillaryBuffer::new(&mut ancillary);
	use rustix::net::RecvAncillaryMessage::ScmRights;
	let mut buffer = [0; std::mem::size_of::<Message>()];
	let mut len = recvmsg(&fd, &mut buffer, &mut ancillary);
	if len == 0 {
		return None;
	}
	if len < buffer.len() {
		len += recvmsg(fd, &mut buffer[len..], &mut ancillary);
	}
	assert_eq!(len, buffer.len());
	let message = *bytemuck::from_bytes(&buffer);
	let any_fd = ancillary.drain().next().map(|msg| {
		let ScmRights(mut fds) = msg else { unreachable!() };
		fds.next().unwrap()
	});
	Some((message, any_fd))
}

pub(crate) enum Type {
	UInt,
	Int,
	Array,
	String,
}
#[track_caller]
fn args<const N: usize>(ref fd: impl rustix::fd::AsFd, types: [Type; N]) -> [Arg; N] {
	types.map(|r#type| {
		let mut ancillary = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
		let mut ancillary = rustix::net::RecvAncillaryBuffer::new(&mut ancillary);
		let mut read = |buffer: &mut [u8]| recvmsg(fd, buffer, &mut ancillary);
		let mut buffer = [0; 4];
		read(&mut buffer);
		let u32 = || *bytemuck::from_bytes::<u32>(&buffer);
		use Type::*;
		match r#type {
			UInt => Arg::UInt(u32()),
			Int => Arg::Int(u32() as i32),
			Array => {
				let len = u32();
				let array = {
					let mut buf = {
						let mut vec = Vec::new();
						vec.resize((len as usize + 3) / 4 * 4, 0);
						vec
					};
					read(&mut buf);
					buf.truncate(len as usize);
					buf
				};
				Arg::Array(array.into_boxed_slice())
			}
			String => {
				let len = u32();
				let string = {
					let mut buf = {
						let mut vec = Vec::new();
						vec.resize((len as usize + 3) / 4 * 4, 0);
						vec
					};
					read(&mut buf);
					buf.truncate(len as usize - 1);
					buf
				};
				Arg::String(std::string::String::from_utf8(string).unwrap())
			}
		}
	})
}

pub struct Server {
	pub(super) server: std::cell::RefCell<rustix::fd::OwnedFd>,
	pub(super) last_id: std::sync::atomic::AtomicU32,
	pub(super) names: std::sync::Mutex<Vec<(u32, &'static str)>>,
}

impl Server {
	pub fn connect() -> Self {
		let socket = rustix::net::socket(rustix::net::AddressFamily::UNIX, rustix::net::SocketType::STREAM, None).unwrap();
		let addr = rustix::net::SocketAddrUnix::new(
			[std::env::var_os("XDG_RUNTIME_DIR").unwrap().to_str().unwrap(), "/", std::env::var_os("WAYLAND_DISPLAY").unwrap().to_str().unwrap()]
				.concat(),
		)
		.unwrap();
		rustix::net::connect(&socket, &addr).unwrap();
		Self {
			server: std::cell::RefCell::new(socket),
			last_id: std::sync::atomic::AtomicU32::new(2),
			names: std::sync::Mutex::new([(1, "display")].into()),
		}
	}
	pub(crate) fn next_id(&self, name: &'static str) -> u32 {
		let id = self.last_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
		self.names.lock().unwrap().push((id, name));
		id
	}
	pub fn new<'s: 't, 't, T: From<(&'t Self, u32)>>(&'s self, name: &'static str) -> T {
		(self, self.next_id(name)).into()
	}
	#[track_caller]
	fn sendmsg<const N: usize>(&self, id: u32, opcode: u16, args: [Arg; N], fd: Option<rustix::fd::BorrowedFd>) {
		assert!(opcode <= 11, "{opcode}");
		let mut request = Vec::new();
		let size = (2
			+ N as u32
			+ args.iter().map(|arg| if let Arg::String(arg) = arg { (arg.as_bytes().len() as u32 + 1 + 3) / 4 } else { 0 }).sum::<u32>())
			* 4;
		request.extend_from_slice(bytemuck::bytes_of(&Message { id, opcode, size: size as u16 }));
		for arg in args {
			use Arg::*;
			match arg {
				UInt(arg) => {
					request.extend_from_slice(bytemuck::bytes_of(&arg));
				}
				Int(arg) => {
					request.extend_from_slice(bytemuck::bytes_of(&arg));
				}
				String(arg) => {
					request.extend_from_slice(bytemuck::bytes_of::<u32>(&(arg.as_bytes().len() as u32 + 1)));
					request.extend_from_slice(arg.as_bytes());
					request.extend_from_slice(&[0]);
					while request.len() % 4 != 0 {
						request.extend_from_slice(&[0]);
					}
				}
				_ => unimplemented!("{arg:?}"),
			};
		}
		assert!(request.len() == size as usize);
		if let Some(fd) = fd {
			use rustix::net::SendAncillaryMessage::ScmRights;
			let ref fds = [fd];
			let mut buffer = vec![std::mem::MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(fds.len()))];
			let mut buffer = rustix::net::SendAncillaryBuffer::new(&mut buffer);
			assert!(buffer.push(ScmRights(fds)));
			rustix::net::sendmsg(&*self.server.borrow(), &[rustix::io::IoSlice::new(&request)], &mut buffer, rustix::net::SendFlags::empty())
				.unwrap();
		} else {
			if let Err(e) = {
				let r = rustix::io::write(&*self.server.borrow(), &request);
				r
			} {
				std::eprintln!("Error: {}", e);
				loop {
					let Some((Message { id, opcode, .. }, None)) = message(&*self.server.borrow()) else { unreachable!() };
					/**/
					if id == 1 && opcode == display::error {
						use Arg::*;
						let [UInt(id), UInt(code), String(message)] = self.args({
							use Type::*;
							[UInt, UInt, String]
						}) else {
							unreachable!()
						};
						panic!("{id} {code} {message}");
					} else {
						std::println!("{id} {opcode}");
					}
				}
			}
		}
	}
	#[track_caller]
	fn request<const N: usize>(&self, id: u32, opcode: u16, args: [Arg; N]) {
		self.sendmsg(id, opcode, args, None)
	}
	pub(crate) fn args<const N: usize>(&self, types: [Type; N]) -> [Arg; N] {
		args(&*self.server.borrow(), types)
	}
	pub(crate) fn globals<const M: usize, const N: usize>(
		&self, registry: &Registry, single_interfaces: [&'static str; M], multiple_interfaces: [&'static str; N],
	) -> ([u32; M], [Box<[u32]>; N]) {
		let mut single = [0; M];
		let mut multiple = [(); N].map(|_| Vec::new());
		while single.iter().any(|&id| id == 0) || multiple.iter().any(|ids| ids.is_empty()) {
			let Some((Message { id, opcode, .. }, None)) = message(&*self.server.borrow()) else { unreachable!() };
			assert!(id == registry.id && opcode == registry::global);
			use Arg::*;
			let args = {
				use Type::*;
				self.args([UInt, String, UInt])
			};
			let [UInt(name), String(interface), UInt(version)] = args else { panic!("{args:?}") };
			if let Some(index) = single_interfaces.iter().position(|&item| item == interface) {
				let id = self.next_id(single_interfaces[index]);
				registry.bind(name, &interface, version, id);
				//println!("{interface} {version}");
				single[index] = id;
			} else if let Some(index) = multiple_interfaces.iter().position(|&item| item == interface) {
				let id = self.next_id(multiple_interfaces[index]);
				registry.bind(name, &interface, version, id);
				multiple[index].push(id);
			}
		}
		(single, multiple.map(|v| v.into_boxed_slice()))
	}
}

// display: sync, get_registry(registry); error(id, code, message: string)
pub(crate) mod display {
	pub const error: u16 = 0;
	pub const delete_id: u16 = 1;
	enum Requests {
		sync,
		get_registry,
	}
	use super::{Arg::*, *};
	pub struct Display<'t> {
		pub(crate) server: &'t Server,
		pub(crate) id: u32,
	}
	impl<'t> From<(&'t Server, u32)> for Display<'t> {
		fn from((server, id): (&'t Server, u32)) -> Self {
			Self { server, id }
		}
	}
	impl Display<'_> {
		pub fn get_registry(&self, registry: &Registry) {
			self.server.request(self.id, Requests::get_registry as u16, [UInt(registry.id)]);
		}
	}
}
pub use display::Display;

// registry: bind(name, interface: string, version, id); global(name, interface: string, version)
pub(crate) mod registry {
	pub const global: u16 = 0;
	enum Requests {
		bind,
	}
	use super::{Arg::*, Server};
	pub struct Registry<'t> {
		pub(crate) server: &'t Server,
		pub(crate) id: u32,
	}
	impl<'t> From<(&'t Server, u32)> for Registry<'t> {
		fn from((server, id): (&'t Server, u32)) -> Self {
			Self { server, id }
		}
	}
	impl Registry<'_> {
		pub fn bind(&self, name: u32, interface: &str, version: u32, id: u32) {
			self.server.request(self.id, Requests::bind as u16, [UInt(name), String(interface.into()), UInt(version), UInt(id)]);
		}
	}
}
pub use registry::Registry;

// buffer: destroy; release
pub(crate) mod buffer {
	pub const release: u16 = 0;
	enum Requests {
		destroy,
	}
	use super::Server;
	pub struct Buffer<'t> {
		server: &'t Server,
		pub(crate) id: u32,
		pub(crate) width: u32,
		pub(crate) height: u32,
	}
	impl<'t> From<(&'t Server, u32)> for Buffer<'t> {
		fn from((server, id): (&'t Server, u32)) -> Self {
			Self { server, id, width: 0, height: 0 }
		}
	}
	impl Drop for Buffer<'_> {
		fn drop(&mut self) {
			assert!(self.width != 0 && self.height != 0);
			self.server.request(self.id, Requests::destroy as u16, [])
		}
	}
}
pub use buffer::Buffer;

// shm: create_pool(id, fd, size); format(format)
pub(crate) mod shm {
	pub const format: u16 = 0;
	enum Requests {
		create_pool,
	}
	use super::{Arg::*, Server, *};
	pub struct Shm<'t> {
		pub(crate) server: &'t Server,
		pub(crate) id: u32,
	}
	pub(crate) mod pool {
		enum Requests {
			create_buffer,
			destroy,
			_resize,
		}
		use super::*;
		pub struct Pool<'t> {
			pub(crate) server: &'t Server,
			pub(crate) id: u32,
			pub(crate) size: usize,
		}
		impl<'t> From<(&'t Server, u32)> for Pool<'t> {
			fn from((server, id): (&'t Server, u32)) -> Self {
				Self { server, id, size: 0 }
			}
		}
		pub enum Format {
			argb8888,
			xrgb8888,
		}
		impl Pool<'_> {
			pub fn create_buffer(&self, buffer: &mut Buffer, offset: u32, width: u32, height: u32, stride: u32, format_: Format) {
				assert!(buffer.width == 0 && buffer.height == 0);
				buffer.width = width;
				buffer.height = height;
				self.server.request(
					self.id,
					Requests::create_buffer as u16,
					[UInt(buffer.id), Int(offset as i32), Int(width as i32), Int(height as i32), Int(stride as i32), UInt(format_ as u32)],
				)
			}
		}
		impl Drop for Pool<'_> {
			fn drop(&mut self) {
				assert!(self.size != 0);
				self.server.request(self.id, Requests::destroy as u16, [])
			}
		}
	}
	pub use pool::Pool;
	impl Shm<'_> {
		pub fn create_pool(&self, pool: &mut Pool, fd: impl rustix::fd::AsFd, size: usize) {
			assert!(pool.size == 0);
			pool.size = size;
			self.server.sendmsg(self.id, Requests::create_pool as u16, [UInt(pool.id), Int(size as i32)], Some(fd.as_fd()))
		}
	}
}
pub use shm::Shm;

// dmabuf: destroy, create_params(params), get_default_feedback(feedback), get_surface_feedback(feedback, surface); format, modifier
pub(crate) mod dmabuf {
	pub const format: u16 = 0;
	pub const modifier: u16 = 1;
	enum Requests {
		_destroy,
		create_params,
		_get_default_feedback,
		get_surface_feedback,
	}
	use super::{Arg::*, Server, *};
	pub struct DMABuf<'t> {
		pub(crate) server: &'t Server,
		pub(crate) id: u32,
	}
	// params: destroy, add(fd, plane_index, offset, stride, modifier_hi, modifier_lo), create(width, height, format, flags); created, failed
	pub(crate) mod params {
		pub const created: u16 = 0;
		pub const failed: u16 = 1;
		enum Requests {
			destroy,
			add,
			_create,
			create_immed,
		}
		use super::*;
		pub struct Params<'t> {
			pub(crate) server: &'t Server,
			pub(crate) id: u32,
			pub(crate) created: bool,
		}
		impl<'t> From<(&'t Server, u32)> for Params<'t> {
			fn from((server, id): (&'t Server, u32)) -> Self {
				Self { server, id, created: false }
			}
		}
		impl Params<'_> {
			#[track_caller]
			pub fn add(&self, fd: impl rustix::fd::AsFd, plane_index: u32, offset: u32, stride: u32, modifier_hi: u32, modifier_lo: u32) {
				assert!(self.created);
				self.server.sendmsg(
					self.id,
					Requests::add as u16,
					[UInt(plane_index), UInt(offset), UInt(stride), UInt(modifier_hi), UInt(modifier_lo)],
					Some(fd.as_fd()),
				)
			}
			pub fn create_immed(&self, buffer: &mut Buffer, width: u32, height: u32, format_: u32, flags: u32) {
				assert!(self.created);
				buffer.width = width;
				buffer.height = height;
				self.server.request(self.id, Requests::create_immed as u16, [UInt(buffer.id), UInt(width), UInt(height), UInt(format_), UInt(flags)])
			}
		}
		impl Drop for Params<'_> {
			fn drop(&mut self) {
				assert!(self.created);
				self.server.request(self.id, Requests::destroy as u16, [])
			}
		}
	}
	pub use params::Params;
	// feedback: destroy; done, format_table(fd, size), main_device(device), tranche_done, tranche_target_device(device), tranche_formats, tranche_flags(flags)
	pub(crate) mod feedback {
		pub const done: u16 = 0;
		pub const format_table: u16 = 1;
		pub const main_device: u16 = 2;
		pub const tranche_done: u16 = 3;
		pub const tranche_target_device: u16 = 4;
		pub const tranche_formats: u16 = 5;
		pub const tranche_flags: u16 = 6;
		enum Requests {
			destroy,
		}
		use super::*;
		pub struct Feedback<'t> {
			pub(crate) server: &'t Server,
			pub(crate) id: u32,
		}
		impl<'t> From<(&'t Server, u32)> for Feedback<'t> {
			fn from((server, id): (&'t Server, u32)) -> Self {
				Self { server, id }
			}
		}
		impl Drop for Feedback<'_> {
			fn drop(&mut self) {
				self.server.request(self.id, Requests::destroy as u16, [])
			}
		}
	}
	pub use feedback::Feedback;
	impl DMABuf<'_> {
		#[track_caller]
		pub fn create_params(&self, params: &mut Params) {
			params.created = true;
			self.server.request(self.id, Requests::create_params as u16, [UInt(params.id)])
		}
		#[track_caller]
		pub fn get_surface_feedback(&self, feedback: &Feedback, surface: &Surface) {
			self.server.request(self.id, Requests::get_surface_feedback as u16, [UInt(feedback.id), UInt(surface.id)])
		}
	}
}
pub use self::dmabuf::DMABuf;

// compositor: create_surface(surface)
pub(crate) mod compositor {
	enum Requests {
		create_surface,
	}
	use super::{Arg::*, *};
	pub struct Compositor<'t> {
		pub(crate) server: &'t Server,
		pub(crate) id: u32,
	}
	impl<'t> From<(&'t Server, u32)> for Compositor<'t> {
		fn from((server, id): (&'t Server, u32)) -> Self {
			Self { server, id }
		}
	}
	impl Compositor<'_> {
		pub fn create_surface(&self, surface: &Surface) {
			self.server.request(self.id, Requests::create_surface as u16, [UInt(surface.id)]);
		}
	}
}
pub use compositor::Compositor;

//output: ; geometry(x, y, w_mm, h_mm, subpixel, make: string, model: string, transform), mode(flags, width, height, refresh), done, scale(factor)
pub(crate) mod output {
	pub const geometry: u16 = 0;
	pub const mode: u16 = 1;
	pub const done: u16 = 2;
	pub const scale: u16 = 3;
	pub const name: u16 = 4;
	pub const description: u16 = 5;
	enum Requests {}
	use super::Server;
	pub struct Output<'t> {
		pub(crate) server: &'t Server,
		pub(crate) id: u32,
	}
	impl<'t> From<(&'t Server, u32)> for Output<'t> {
		fn from((server, id): (&'t Server, u32)) -> Self {
			Self { server, id }
		}
	}
	impl Output<'_> {}
}
pub use output::Output;

// callback: done(timestamp_ms)
pub(crate) mod callback {
	pub const done: u16 = 0;
	use super::Server;
	pub struct Callback<'t> {
		server: &'t Server,
		pub(crate) id: u32,
	}
	impl<'t> From<(&'t Server, u32)> for Callback<'t> {
		fn from((server, id): (&'t Server, u32)) -> Self {
			Self { server, id }
		}
	}
	impl Callback<'_> {}
}
pub use callback::Callback;

// surface: enter(output), leave, preferred_buffer_scale(factor); attach(buffer, x, y), commit, set_buffer_scale(factor), damage_buffer(x,y,w,h); enter(output), leave(output)
pub(crate) mod surface {
	pub const enter: u16 = 0;
	pub const leave: u16 = 1;
	pub const preferred_buffer_scale: u16 = 2;
	enum Requests {
		destroy,
		attach,
		_damage,
		frame,
		set_opaque_region,
		set_input_region,
		commit,
		set_buffer_transform,
		set_buffer_scale,
		damage_buffer,
	}
	use super::{Arg::*, *};
	pub struct Surface<'t> {
		server: &'t Server,
		pub(crate) id: u32,
	}
	impl<'t> From<(&'t Server, u32)> for Surface<'t> {
		fn from((server, id): (&'t Server, u32)) -> Self {
			Self { server, id }
		}
	}
	impl Surface<'_> {
		#[track_caller]
		pub fn attach(&self, buffer: &Buffer, x: u32, y: u32) {
			self.server.request(self.id, Requests::attach as u16, [UInt(buffer.id), UInt(x), UInt(y)]);
		}
		pub fn frame(&self, callback: &Callback) {
			self.server.request(self.id, Requests::frame as u16, [UInt(callback.id)]);
		}
		pub fn commit(&self) {
			self.server.request(self.id, Requests::commit as u16, []);
		}
		#[track_caller]
		pub fn set_buffer_scale(&self, factor: u32) {
			self.server.request(self.id, Requests::set_buffer_scale as u16, [UInt(factor)]);
		}
		pub fn damage_buffer(&self, x: u32, y: u32, w: u32, h: u32) {
			self.server.request(self.id, Requests::damage_buffer as u16, [UInt(x), UInt(y), UInt(w), UInt(h)]);
		}
	}
}
pub use surface::Surface;

// seat: get_pointer(pointer), get_keyboard(keyboard); capabilities(capabilities), name(name: string)
pub(crate) mod seat {
	pub const capabilities: u16 = 0;
	pub const name: u16 = 1;
	enum Requests {
		get_pointer,
		get_keyboard,
	}
	use super::{Arg::*, *};
	pub struct Seat<'t> {
		pub(crate) server: &'t Server,
		pub(crate) id: u32,
	}
	impl<'t> From<(&'t Server, u32)> for Seat<'t> {
		fn from((server, id): (&'t Server, u32)) -> Self {
			Self { server, id }
		}
	}
	impl Seat<'_> {
		pub fn get_pointer(&self, pointer: &Pointer) {
			self.server.request(self.id, Requests::get_pointer as u16, [UInt(pointer.id)]);
		}
		pub fn get_keyboard(&self, keyboard: &Keyboard) {
			self.server.request(self.id, Requests::get_keyboard as u16, [UInt(keyboard.id)]);
		}
	}
}
pub use seat::Seat;

// pointer: set_cursor(enter: serial, surface, hotspot_x, hotspot_y); enter(serial, surface, surface_x, surface_y), leave(serial, surface), motion(time, surface_x, surface_y), button(serial, time, button, state), axis(time, axis, value), frame, axis_source(_), axis_stop(time, axis), axis_value120(axis, value), axis_relative_direction(axis, direction)
pub(crate) mod pointer {
	pub const enter: u16 = 0;
	pub const leave: u16 = 1;
	pub const motion: u16 = 2;
	pub const button: u16 = 3;
	pub const axis: u16 = 4;
	pub const frame: u16 = 5;
	pub const axis_source: u16 = 6;
	pub const axis_stop: u16 = 7;
	pub const axis_value120: u16 = 9;
	pub const axis_relative_direction: u16 = 10;
	enum Requests {
		set_cursor,
	}
	use super::{Arg::*, *};
	pub struct Pointer<'t> {
		server: &'t Server,
		pub(crate) id: u32,
	}
	impl<'t> From<(&'t Server, u32)> for Pointer<'t> {
		fn from((server, id): (&'t Server, u32)) -> Self {
			Self { server, id }
		}
	}
	impl Pointer<'_> {
		pub fn set_cursor(&self, serial: u32, surface: &Surface, hotspot_x: u32, hotspot_y: u32) {
			self.server.request(self.id, Requests::set_cursor as u16, [UInt(serial), UInt(surface.id), UInt(hotspot_x), UInt(hotspot_y)]);
		}
	}
}
pub use pointer::Pointer;

// keyboard: ; keymap(format, fd, size), enter(serial, surface, keys: array), leave(serial, surface), key(serial, time, key, state), modifiers(serial, depressed, latched, locked, group), repeat_info(rate, delay)
pub(crate) mod keyboard {
	pub const keymap: u16 = 0;
	pub const enter: u16 = 1;
	pub const leave: u16 = 2;
	pub const key: u16 = 3;
	pub const modifiers: u16 = 4;
	pub const repeat_info: u16 = 5;
	enum Requests {}
	use super::Server;
	pub struct Keyboard<'t> {
		server: &'t Server,
		pub(crate) id: u32,
	}
	impl<'t> From<(&'t Server, u32)> for Keyboard<'t> {
		fn from((server, id): (&'t Server, u32)) -> Self {
			Self { server, id }
		}
	}
	impl Keyboard<'_> {}
}
pub use keyboard::Keyboard;

// wm_base: destroy, create_positioner, get_xdg_surface(xdg_surface, surface), pong(serial); ping(serial)
pub(crate) mod wm_base {
	pub const ping: u16 = 0;
	enum Requests {
		destroy,
		create_positioner,
		get_xdg_surface,
		pong,
	}
	use super::{Arg::*, *};
	pub struct WmBase<'t> {
		pub(crate) server: &'t Server,
		pub(crate) id: u32,
	}
	impl<'t> From<(&'t Server, u32)> for WmBase<'t> {
		fn from((server, id): (&'t Server, u32)) -> Self {
			Self { server, id }
		}
	}
	impl WmBase<'_> {
		pub fn get_xdg_surface(&self, xdg_surface: &XdgSurface, surface: &Surface) {
			self.server.request(self.id, Requests::get_xdg_surface as u16, [UInt(xdg_surface.id), UInt(surface.id)]);
		}
		pub fn pong(&self, serial: u32) {
			self.server.request(self.id, Requests::pong as u16, [UInt(serial)])
		}
	}
}
pub use wm_base::WmBase;

// xdg_surface: destroy, get_toplevel(toplevel), get_popup, set_window_geometry, ack_configure(serial); configure(serial)
pub(crate) mod xdg_surface {
	pub const configure: u16 = 0;
	enum Requests {
		destroy,
		get_toplevel,
		get_popup,
		set_window_geometry,
		ack_configure,
	}
	use super::{Arg::*, *};
	pub struct XdgSurface<'t> {
		server: &'t Server,
		pub(crate) id: u32,
	}
	impl<'t> From<(&'t Server, u32)> for XdgSurface<'t> {
		fn from((server, id): (&'t Server, u32)) -> Self {
			Self { server, id }
		}
	}
	impl XdgSurface<'_> {
		pub fn get_toplevel(&self, toplevel: &Toplevel) {
			self.server.request(self.id, Requests::get_toplevel as u16, [UInt(toplevel.id)]);
		}
		pub fn ack_configure(&self, serial: u32) {
			self.server.request(self.id, Requests::ack_configure as u16, [UInt(serial)])
		}
	}
}
pub use xdg_surface::XdgSurface;

// toplevel: set_title(title: string), set_app_id, show_window_menu, _move, resize, set_max_size, set_min_size, set_maximized, unset_maximized, set_fullscreen(output?); configure(width, height, states: array), close, configure_bounds(width, height), wm_capabilities
pub(crate) mod toplevel {
	pub const configure: u16 = 0;
	pub const close: u16 = 1;
	pub const configure_bounds: u16 = 2;
	pub const wm_capabilities: u16 = 3;
	enum Requests {
		destroy,
		set_parent,
		set_title,
		set_app_id,
		show_window_menu,
		_move,
		resize,
		set_max_size,
		set_min_size,
		set_maximized,
		unset_maximized,
		set_fullscreen,
	}
	use super::{Arg::*, *};
	pub struct Toplevel<'t> {
		server: &'t Server,
		pub(crate) id: u32,
	}
	impl<'t> From<(&'t Server, u32)> for Toplevel<'t> {
		fn from((server, id): (&'t Server, u32)) -> Self {
			Self { server, id }
		}
	}
	impl Toplevel<'_> {
		pub fn set_title(&self, title: &str) {
			self.server.request(self.id, Requests::set_title as u16, [String(title.into())]);
		}
		pub fn set_fullscreen(&self, output: Option<&Output>) {
			self.server.request(self.id, Requests::set_fullscreen as u16, [UInt(output.map(|o| o.id).unwrap_or(0))]);
		}
	}
}
pub use toplevel::Toplevel;

// syncobj: destroy, get_surface(id, surface), import_timeline(id, fd)
pub(crate) mod syncobj {
	enum Requests {
		destroy,
		get_surface,
		import_timeline,
	}
	use super::{Arg::*, *};
	pub struct SyncObj<'t> {
		pub(crate) server: &'t Server,
		pub(crate) id: u32,
	}
	impl<'t> From<(&'t Server, u32)> for SyncObj<'t> {
		fn from((server, id): (&'t Server, u32)) -> Self {
			Self { server, id }
		}
	}
	impl SyncObj<'_> {
		pub fn get_surface(&self, syncobj_surface: &SyncObjSurface, surface: &Surface) {
			self.server.request(self.id, Requests::get_surface as u16, [UInt(syncobj_surface.id), UInt(surface.id)]);
		}
		pub fn import_timeline(&self, timeline: &Timeline, fd: impl rustix::fd::AsFd) {
			self.server.sendmsg(self.id, Requests::import_timeline as u16, [UInt(timeline.id)], Some(fd.as_fd()))
		}
	}
	impl Drop for SyncObj<'_> {
		fn drop(&mut self) {
			self.server.request(self.id, Requests::destroy as u16, [])
		}
	}
}
//pub use syncobj::SyncObj;

// syncobj_timeline: destroy
pub(crate) mod syncobj_timeline {
	enum Requests {
		destroy,
	}
	use super::Server;
	pub struct Timeline<'t> {
		pub(crate) server: &'t Server,
		pub(crate) id: u32,
	}
	impl<'t> From<(&'t Server, u32)> for Timeline<'t> {
		fn from((server, id): (&'t Server, u32)) -> Self {
			Self { server, id }
		}
	}
	impl Drop for Timeline<'_> {
		fn drop(&mut self) {
			self.server.request(self.id, Requests::destroy as u16, [])
		}
	}
}
pub use syncobj_timeline::Timeline;

// syncobj_surface: destroy, set_acquire_point(timeline, point: u64), set_release_point(timeline, point: u64)
pub(crate) mod syncobj_surface {
	enum Requests {
		destroy,
		set_acquire_point,
		set_release_point,
	}
	use super::{Arg::*, *};
	pub struct SyncObjSurface<'t> {
		pub(crate) server: &'t Server,
		pub(crate) id: u32,
	}
	impl<'t> From<(&'t Server, u32)> for SyncObjSurface<'t> {
		fn from((server, id): (&'t Server, u32)) -> Self {
			Self { server, id }
		}
	}
	impl SyncObjSurface<'_> {
		pub fn set_acquire_point(&self, timeline: &Timeline, point: u64) {
			self.server.request(self.id, Requests::set_acquire_point as u16, [UInt(timeline.id), UInt((point >> 32) as u32), UInt(point as u32)]);
		}
		pub fn set_release_point(&self, timeline: &Timeline, point: u64) {
			self.server.request(self.id, Requests::set_release_point as u16, [UInt(timeline.id), UInt((point >> 32) as u32), UInt(point as u32)]);
		}
	}
	impl Drop for SyncObjSurface<'_> {
		fn drop(&mut self) {
			self.server.request(self.id, Requests::destroy as u16, [])
		}
	}
}
pub use syncobj_surface::SyncObjSurface;

/*// drm_lease_connector: destroy; name(string), description(string), connector_id(uint), done, withdrawn
pub(crate) mod drm_lease_connector {
	const name: u16 = 0; const description: u16 = 1; const connector_id: u16 = 2; const done: u16 = 3; const withdrawn: u16 = 4;
	enum Requests { destroy }
	use super::Server;
	pub struct Connector<'t>{server: &'t Server, pub(crate) id: u32}
	impl<'t> From<(&'t Server, u32)> for Connector<'t> { fn from((server, id): (&'t Server, u32)) -> Self { Self{server, id} }}
	impl Connector<'_> {
		pub fn destroy(&self) { self.server.request(self.id, Requests::destroy as u16, []); }
	}
}
pub use drm_lease_connector::Connector;

// drm_lease: destroy, lease_fd(fd), finished
pub(crate) mod drm_lease {
	const lease_fd: u16 = 0; const finished: u16 = 1;
	enum Requests { destroy }
	use super::Server;
	pub struct Lease<'t>{server: &'t Server, pub(crate) id: u32}
	impl<'t> From<(&'t Server, u32)> for Lease<'t> { fn from((server, id): (&'t Server, u32)) -> Self { Self{server, id} }}
	impl Lease<'_> {
		pub fn destroy(&self) { self.server.request(self.id, Requests::destroy as u16, []); }
	}
}
pub use drm_lease::Lease;

// drm_lease_request: request_connector(connector), submit(lease)
pub(crate) mod drm_lease_request {
	enum Requests { request_connector, submit }
	use super::{Arg::*, *};
	pub struct LeaseRequest<'t>{server: &'t Server, pub(crate) id: u32}
	impl<'t> From<(&'t Server, u32)> for LeaseRequest<'t> { fn from((server, id): (&'t Server, u32)) -> Self { Self{server, id} }}
	impl LeaseRequest<'_> {
		pub fn request_connector(&self, connector: &Connector) { self.server.request(self.id, Requests::request_connector as u16, [UInt(connector.id)]); }
		pub fn submit(&self, lease: &Lease) { self.server.request(self.id, Requests::submit as u16, [UInt(lease.id)]); }
	}
}
pub use drm_lease_request::LeaseRequest;

// drm_lease_device: create_lease_request(id), release; drm_fd(fd), connector(connector), done, released
pub(crate) mod drm_lease_device {
	pub const drm_fd: u16 = 0; pub const connector: u16 = 1; pub const done: u16 = 2; pub const released: u16 = 3;
	enum Requests { create_lease_request, release }
	use super::{Arg::*, *};
	pub struct LeaseDevice<'t>{pub(crate) server: &'t Server, pub(crate) id: u32}
	impl<'t> From<(&'t Server, u32)> for LeaseDevice<'t> { fn from((server, id): (&'t Server, u32)) -> Self { Self{server, id} }}
	impl LeaseDevice<'_> {
		pub fn create_lease_request(&self, lease_request: &LeaseRequest) { self.server.request(self.id, Requests::create_lease_request as u16, [UInt(lease_request.id)]); }
		pub fn release(&self) { self.server.request(self.id, Requests::release as u16, []); }
	}
}
pub use drm_lease_device::LeaseDevice;*/
