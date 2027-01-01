pub struct Face<'t>(rustybuzz::Face<'t>);
impl<'t> core::ops::Deref for Face<'t> {
	type Target = rustybuzz::Face<'t>;
	fn deref(&self) -> &<Self as core::ops::Deref>::Target {
		&self.0
	}
}
pub use rustybuzz::ttf_parser::{self, GlyphId};
use vector::{Rect, num::Ratio, vec2, xy};
impl<'t> Face<'t> {
	pub fn advance(&self, codepoint: char) -> u32 {
		self.glyph_hor_advance(self.glyph_index(codepoint).unwrap()).unwrap() as u32
	}
	pub fn bbox(&self, id: GlyphId) -> Option<Rect> {
		let r = self.glyph_bounding_box(id)?;
		Some(Rect { min: xy { x: r.x_min.into(), y: r.y_min.into() }, max: xy { x: r.x_max.into(), y: r.y_max.into() } })
	}
}
mod cubic;
mod quad;
mod raster;

use {cubic::cubic, image::Image, quad::quad, raster::line};
struct Outline<'t> {
	scale: Ratio, /*f32 loses precision*/
	x_min: f32,
	y_max: f32,
	target: &'t mut Image<&'t mut [f32]>,
	first: Option<vec2>,
	p0: Option<vec2>,
}
impl Outline<'_> {
	fn map(&self, x: f32, y: f32) -> vec2 {
		vec2 { x: self.scale * x - self.x_min, y: -(self.scale * y) + self.y_max }
	}
}
impl ttf_parser::OutlineBuilder for Outline<'_> {
	fn move_to(&mut self, x: f32, y: f32) {
		let p0 = self.map(x, y);
		self.p0 = Some(p0);
		self.first = Some(p0);
	}
	fn line_to(&mut self, x: f32, y: f32) {
		let p0 = self.p0.unwrap();
		let p1 = self.map(x, y);
		line(self.target, p0, p1);
		self.p0 = Some(p1);
	}
	fn quad_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32) {
		let p0 = self.p0.unwrap();
		let p1 = self.map(x1, y1);
		let p2 = self.map(x2, y2);
		let mut pp = p0;
		quad(p0, p1, p2, |p| {
			line(&mut self.target, pp, p);
			pp = p
		});
		self.p0 = Some(p2);
	}
	fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x3: f32, y3: f32) {
		let p0 = self.p0.unwrap();
		let p1 = self.map(x1, y1);
		let p2 = self.map(x2, y2);
		let p3 = self.map(x3, y3);
		let mut pp = p0;
		cubic(p0, p1, p2, p3, |p| {
			line(&mut self.target, pp, p);
			pp = p;
		});
		self.p0 = Some(p3);
	}
	fn close(&mut self) {
		line(&mut self.target, self.p0.unwrap(), self.first.unwrap());
		self.first = None;
		self.p0 = None;
	}
}

pub fn rasterize(face: &Face, scale: Ratio, id: GlyphId, bbox: Rect) -> Image<Box<[f32]>> {
	let x_min = scale.ifloor(bbox.min.x) - 1; // Correct rasterization with f32 roundoff without bound checking
	let y_max = scale.iceil(bbox.max.y);
	let size = xy {
		x: (scale.iceil(bbox.max.x) - x_min).max(1) as u32 + 2,
		y: (y_max - scale.ifloor(bbox.min.y)).max(1) as u32 + 2,
	};
	let mut target = Image::new(size, Box::from_iter(std::iter::repeat(0.).take((size.y * size.x + 1) as usize)));
	face.outline_glyph(
		id,
		&mut Outline { scale: scale.into(), x_min: x_min as f32, y_max: y_max as f32, target: &mut target.as_mut(), first: None, p0: None },
	)
	.unwrap();
	raster::fill(&target.as_ref())
}

/*pub struct PathEncoder<'t> { pub scale : f32, pub offset: vec2, pub path_encoder: piet_gpu::stages::PathEncoder<'t> }
impl PathEncoder<'_> { fn map(&self, x : f32, y : f32) -> [f32; 2] { (self.offset+self.scale*vec2{x,y: -y}).into() } }
impl ttf_parser::OutlineBuilder for PathEncoder<'_> {
	fn move_to(&mut self, x: f32, y: f32) {
		let [x,y] = self.map(x,y);
		self.path_encoder.move_to(x, y)
	}
	fn line_to(&mut self, x: f32, y: f32) {
		let [x,y] = self.map(x,y);
		self.path_encoder.line_to(x, y)
	}
	fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
		let [[x1,y1], [x,y]] = [self.map(x1,y1), self.map(x,y)];
		self.path_encoder.quad_to(x1,y1, x,y)
	}
	fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x3: f32, y3: f32) {
		 let [[x1,y1], [x2,y2], [x3,y3]] = [self.map(x1,y1), self.map(x2,y2), self.map(x3,y3)];
		self.path_encoder.cubic_to(x1,y1, x2,y2, x3,y3)
	}
	fn close(&mut self) { self.path_encoder.close_path(); }
}*/

#[cfg(any(target_os = "linux", target_os = "android"))]
mod memory_map {
	pub struct MemoryMap {
		ptr: *mut core::ffi::c_void,
		len: usize,
	}
	impl MemoryMap {
		pub fn map<Fd: std::os::fd::AsFd>(fd: Fd) -> rustix::io::Result<Self> {
			unsafe {
				use rustix::{fs, mm};
				let len = fs::fstat(&fd)?.st_size as usize;
				Ok(Self { ptr: mm::mmap(std::ptr::null_mut(), len, mm::ProtFlags::READ, mm::MapFlags::SHARED, fd, 0)?, len })
			}
		}
	}
	impl core::ops::Deref for MemoryMap {
		type Target = [u8];
		fn deref(&self) -> &<Self as core::ops::Deref>::Target {
			unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.len) }
		}
	}
	impl Drop for MemoryMap {
		fn drop(&mut self) {
			unsafe { rustix::mm::munmap(self.ptr, self.len).unwrap() }
		}
	}
	unsafe impl Sync for MemoryMap {}
	unsafe impl Send for MemoryMap {}
}

pub struct Handle<'t>(Face<'t>);
impl<'t> core::ops::Deref for Handle<'t> {
	type Target = Face<'t>;
	fn deref(&self) -> &<Self as core::ops::Deref>::Target {
		&self.0
	}
}
use memory_map::MemoryMap;
pub type File<'t> = owning_ref::OwningHandle<Box<MemoryMap>, Handle<'t>>;
pub fn open<'t>(path: &std::path::Path) -> super::Result<File<'t>> {
	Ok(owning_ref::OwningHandle::new_with_fn(Box::new(MemoryMap::map(&std::fs::File::open(path)?)?), unsafe {
		|map| Handle(Face(rustybuzz::Face::from_slice(&*map, 0).unwrap()))
	}))
}

pub struct ColorGlyph {
	pub image: Image<Box<[image::rgba8]>>,
	pub offset_x: i16,
	pub offset_y: i16,
	pub pixels_per_em: u16,
}

/// Decode a PNG raster color glyph (e.g. NotoColorEmoji CBDT/CBLC bitmap) if present.
pub fn decode_color_glyph(face: &Face, id: GlyphId, target_pixels_per_em: u16) -> Option<ColorGlyph> {
	let raster = face.glyph_raster_image(id, target_pixels_per_em.max(1))?;
	if raster.format != ttf_parser::RasterImageFormat::PNG {
		return None;
	}
	let mut decoder = png::Decoder::new(std::io::Cursor::new(raster.data));
	decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
	let mut reader = decoder.read_info().ok()?;
	let buffer_size = reader.output_buffer_size()?;
	let mut raw = vec![0u8; buffer_size];
	let info = reader.next_frame(&mut raw).ok()?;
	let bytes = &raw[..info.buffer_size()];
	let width = info.width;
	let height = info.height;
	let pixel_count = (width as usize).checked_mul(height as usize)?;
	let mut pixels = Vec::with_capacity(pixel_count);
	match info.color_type {
		png::ColorType::Rgba => {
			for chunk in bytes.chunks_exact(4) {
				// Premultiply RGB by alpha in sRGB domain to match BlendFactor::One / OneMinusSrcAlpha.
				let alpha = chunk[3] as u16;
				let r = ((chunk[0] as u16 * alpha + 127) / 255) as u8;
				let g = ((chunk[1] as u16 * alpha + 127) / 255) as u8;
				let b = ((chunk[2] as u16 * alpha + 127) / 255) as u8;
				pixels.push(image::rgba8 { r, g, b, a: chunk[3] });
			}
		}
		png::ColorType::Rgb => {
			for chunk in bytes.chunks_exact(3) {
				pixels.push(image::rgba8 { r: chunk[0], g: chunk[1], b: chunk[2], a: 255 });
			}
		}
		png::ColorType::GrayscaleAlpha => {
			for chunk in bytes.chunks_exact(2) {
				let alpha = chunk[1] as u16;
				let v = ((chunk[0] as u16 * alpha + 127) / 255) as u8;
				pixels.push(image::rgba8 { r: v, g: v, b: v, a: chunk[1] });
			}
		}
		png::ColorType::Grayscale => {
			for &v in bytes {
				pixels.push(image::rgba8 { r: v, g: v, b: v, a: 255 });
			}
		}
		_ => return None,
	}
	Some(ColorGlyph {
		image: Image::new(xy { x: width, y: height }, pixels.into_boxed_slice()),
		offset_x: raster.x,
		offset_y: raster.y,
		pixels_per_em: raster.pixels_per_em,
	})
}
