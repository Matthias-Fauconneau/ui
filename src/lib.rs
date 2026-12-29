#![allow(incomplete_features)]
#![feature(inherent_associated_types)] // shader uniforms
#![cfg_attr(feature = "text", feature(slice_from_ptr_range))] // shader
pub type Error = Box<dyn core::error::Error>;
pub type Result<T = (), E = Error> = core::result::Result<T, E>;

pub use image::{self, Image};
pub use vector::{self, int2, size, xy};
pub mod vulkan;
pub use {
	std::sync::Arc,
	vulkan::{Commands, Context, ImageView},
};
pub mod widget;
pub use widget::{Event, EventContext, ModifiersState, Widget};
mod app;
pub use app::{GpuPreference, new_trigger, trigger};
#[cfg(not(target_os = "android"))]
pub use app::{run, run_with_gpu, run_with_trigger, run_with_trigger_and_gpu};
#[cfg(target_os = "android")]
pub use app::{
	hide_soft_input, run_android, run_android_with_gpu, run_android_with_trigger, run_android_with_trigger_and_gpu, show_soft_input,
};

#[cfg(feature = "text")]
pub mod font;

pub use image::{rgb, rgbf};
#[allow(non_upper_case_globals)]
pub const black: rgbf = rgb { b: 0., g: 0., r: 0. };
#[allow(non_upper_case_globals)]
pub const white: rgbf = rgb { b: 1., g: 1., r: 1. };
#[allow(non_upper_case_globals)]
pub fn background() -> rgbf {
	black
}
#[allow(non_upper_case_globals)]
pub fn foreground() -> rgbf {
	white
}

#[cfg(feature = "text")]
pub mod text;
#[cfg(feature = "text")]
pub use text::{Text, fit, text};
#[cfg(feature = "edit")]
pub mod edit;
#[cfg(feature = "edit")]
pub use edit::Edit;
#[cfg(feature = "line")]
pub use line::{line, parallelogram};
#[cfg(feature = "graphic")]
pub mod graphic;
#[cfg(feature = "graphic")]
pub use {
	graphic::Graphic,
	vector::num::{Ratio, unit},
};

pub fn time<T>(id: &str, task: impl FnOnce() -> T) -> T {
	let start = std::time::Instant::now();
	let result = task();
	let time = start.elapsed();
	if time >= std::time::Duration::/*SECOND*/from_secs(1) {
		eprintln!("{id}: {time:?}")
	};
	result
}
#[macro_export]
macro_rules! time {
	($arg:expr) => {
		$crate::time(stringify!($arg), || $arg)
	};
}
