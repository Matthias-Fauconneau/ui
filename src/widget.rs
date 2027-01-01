use super::Result;
pub use vector::{int2, size};
pub use {
	crate::vulkan::{Commands, Context, ImageView},
	std::sync::Arc,
};

#[derive(Default, Clone, Copy)]
pub struct ModifiersState {
	pub shift: bool,
	pub ctrl: bool,
	pub logo: bool,
	pub alt: bool,
}

pub struct EventContext {
	pub modifiers_state: ModifiersState,
}

pub type Buttons = u32;

pub enum Event {
	Key(char),
	KeyRelease(char),
	Button { position: int2, button: u8, state: u8 },
	Motion { position: int2, buttons: Buttons },
	Scroll(i32),
	Pinch { scale: f32, center: int2 },
	CrowdTouch { pointer_count: usize, max_touch_major: f32 },
	Stale,
	Idle,
	Trigger,
	PadTrigger(char, i32),
}

pub trait Widget {
	fn size(&mut self, size: size) -> size {
		size
	}
	fn paint(&mut self, context: &Context, commands: &mut Commands, target: Arc<ImageView>, size: size, offset: int2) -> Result;
	fn event(&mut self, context: &Context, commands: &mut Commands, size: size, event_context: &mut EventContext, event: &Event) -> Result<bool> {
		(context, commands, size, event_context, event);
		Ok(false)
	}
}
