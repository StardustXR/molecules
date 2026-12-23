use crate::{
	UIElement, VisualDebug,
	container::Containable,
	input_action::{InputQueue, InputSnapshot, SingleAction, grab_pinch_interact},
	lines::{LineExt, axes, bounding_box},
	transformable::TransformableInterfaces,
};
use glam::{Affine3A, Quat, Vec3, vec3};
use stardust_xr_fusion::{
	Result,
	client::{Client, ClientHandler},
	drawable::{Lines, LinesExt},
	fields::Field,
	query::{QueryableExt, QueryableObject},
	spatial::{PartialTransform, Spatial, SpatialExt, SpatialRef, Transform},
	suis::InputDataType,
	types::Timestamp,
};
use std::{f32::consts::PI, sync::Arc};
use tokio::task::JoinHandle;

fn swing_direction(direction: Vec3) -> Quat {
	let pitch = direction.y.asin();
	let yaw = direction.z.atan2(direction.x);
	Quat::from_rotation_y(-yaw - PI / 2.0) * Quat::from_rotation_x(pitch)
}

#[derive(Debug, Clone, Copy)]
pub enum PointerMode {
	Parent,
	Align,
	Move,
}

#[derive(Debug, Clone, Copy)]
pub struct GrabbableSettings {
	pub max_distance: f32,
	pub pointer_mode: PointerMode,
	pub containable: bool,
	pub poseable: bool,
}
impl Default for GrabbableSettings {
	fn default() -> Self {
		Self {
			max_distance: 0.05,
			pointer_mode: PointerMode::Parent,
			containable: true,
			poseable: true,
		}
	}
}

struct GrabInput {
	pose: Affine3A,
	time: Timestamp,
	actor_changed: bool,
	pointer: Option<PointerInput>,
}
struct PointerInput {
	mode: PointerMode,
	direction: Vec3,
	scroll: f32,
}

#[derive(Debug, Default)]
enum GrabState {
	#[default]
	Idle,
	/// waiting on the anchor to be let go of and the spatial to go under it
	Starting { last_input: Timestamp },
	Held {
		relative_transform: Affine3A,
		pose: Affine3A,
	},
}
impl GrabState {
	/// gives the pose the spatial should move to, if it's held yet
	fn update(&mut self, input: GrabInput, handed_off: bool) -> Option<Affine3A> {
		match self {
			GrabState::Idle => {
				*self = GrabState::Starting {
					last_input: input.time,
				};
			}
			GrabState::Starting { last_input } if input.actor_changed || !handed_off => {
				*last_input = input.time;
			}
			// letting go moves the anchor, so grabbing again right after can still see input
			// from before that
			GrabState::Starting { last_input } if *last_input != input.time => {
				*self = GrabState::Held {
					relative_transform: input.pose.inverse(),
					pose: Affine3A::IDENTITY,
				};
			}
			GrabState::Held {
				relative_transform,
				pose,
			} if input.actor_changed => *relative_transform = input.pose.inverse() * *pose,
			_ => (),
		}
		let GrabState::Held {
			relative_transform,
			pose,
		} = self
		else {
			return None;
		};

		if let Some(pointer) = &input.pointer {
			*relative_transform =
				Affine3A::from_translation(vec3(0.0, 0.0, -pointer.scroll)) * *relative_transform;
		}
		let held_pose = input.pose * *relative_transform;
		*pose = match input.pointer {
			Some(PointerInput {
				mode: PointerMode::Align,
				direction,
				..
			}) => Affine3A::from_rotation_translation(
				swing_direction(direction),
				held_pose.translation.into(),
			),
			Some(PointerInput {
				mode: PointerMode::Move,
				..
			}) => Affine3A::from_rotation_translation(
				pose.to_scale_rotation_translation().1,
				held_pose.translation.into(),
			),
			_ => held_pose,
		};
		Some(*pose)
	}
}

pub struct Grabbable {
	spatial: Spatial,
	spatial_ref: SpatialRef,
	parent: Option<SpatialRef>,
	/// sits on the spatial until it's grabbed, then floats with the spatial under it. input
	/// lags, so measuring it from something moving would make dragging fight itself
	anchor: Spatial,
	anchor_ref: SpatialRef,
	handoff: Option<JoinHandle<()>>,
	/// floats since poses need something still, it catches up with the spatial on each grab
	pose_space: Spatial,
	pose_space_ref: SpatialRef,
	field: Field,
	input: InputQueue,
	grab_action: SingleAction,
	state: GrabState,

	content_lines: Lines,
	root_lines: Lines,
	anchor_lines: Lines,
	pub settings: GrabbableSettings,

	containable: Option<Arc<Containable>>,
	poseable: Option<(TransformableInterfaces, QueryableObject)>,
}
impl Grabbable {
	/// `parent` is what the spatial goes to when it's let go outside a container, none to float
	pub async fn new<H: ClientHandler>(
		client: &Client<H>,
		spatial: Spatial,
		parent: impl Into<Option<SpatialRef>>,
		field: Field,
		settings: GrabbableSettings,
	) -> Result<Self> {
		let parent = parent.into();
		let spatial_ref = spatial.spatial_ref().await?;
		let (anchor, anchor_ref) = Spatial::new(client, &spatial_ref, Transform::IDENTITY).await?;
		let (pose_space, pose_space_ref) =
			Spatial::new_floating(client, &spatial_ref, Transform::IDENTITY).await?;

		let containable = if settings.containable {
			let containable = Containable::new(
				client,
				spatial.clone(),
				parent.clone(),
				spatial_ref.clone(),
				Containable::eval_innermost_container,
			)
			.await?;
			containable.set_auto_reparent(false);
			Some(Arc::new(containable))
		} else {
			None
		};
		let poseable = if settings.poseable {
			let queryable = QueryableObject::new(client, spatial.clone(), field.clone()).await?;
			Some((
				TransformableInterfaces::new(
					client,
					&queryable,
					&spatial_ref,
					&pose_space_ref,
					true,
					true,
					false,
				)
				.await,
				queryable,
			))
		} else {
			None
		};
		let input =
			InputQueue::new(client, spatial.clone(), field.clone(), anchor_ref.clone()).await?;
		let content_lines = Lines::new(client, &spatial, vec![]).await?;
		let root_lines = Lines::new(client, &spatial, vec![]).await?;
		let anchor_lines = Lines::new(client, &anchor, vec![]).await?;
		Ok(Grabbable {
			spatial,
			spatial_ref,
			parent,
			anchor,
			anchor_ref,
			handoff: None,
			pose_space,
			pose_space_ref,
			field,
			input,
			grab_action: SingleAction::default(),
			state: GrabState::default(),
			content_lines,
			root_lines,
			anchor_lines,
			settings,
			containable,
			poseable,
		})
	}

	pub fn field(&self) -> &Field {
		&self.field
	}
	pub fn grab_action(&self) -> &SingleAction {
		&self.grab_action
	}
	pub fn spatial(&self) -> &Spatial {
		&self.spatial
	}

	/// what the grab action's input is relative to, it sits on the spatial until it's grabbed
	/// and stays put from there until it's let go
	pub fn input_space(&self) -> &SpatialRef {
		&self.anchor_ref
	}
	/// where the spatial is in [`Self::input_space`], so it can be adjusted to fit the input
	/// that's holding it
	pub fn held_pose(&self) -> Option<(Vec3, Quat)> {
		let GrabState::Held { pose, .. } = self.state else {
			return None;
		};
		let (_, rot, pos) = pose.to_scale_rotation_translation();
		Some((pos, rot))
	}
	/// the grab wins while it's held, unless this is relative to [`Self::input_space`]
	pub fn set_pose(&mut self, relative_to: &SpatialRef, pos: Vec3, rot: Quat) {
		match &mut self.state {
			GrabState::Idle => (),
			GrabState::Held { pose, .. } if *relative_to == self.anchor_ref => {
				*pose = Affine3A::from_rotation_translation(rot, pos);
			}
			_ => return,
		}
		self.move_to(relative_to.clone(), pos, rot);
	}
	fn pick_up(&mut self) {
		let _ = self
			.pose_space
			.set_transform(self.spatial_ref.clone(), Transform::IDENTITY);
		let (spatial, containable) = (self.spatial.clone(), self.containable.clone());
		let (anchor, anchor_ref) = (self.anchor.clone(), self.anchor_ref.clone());
		self.hand_off(async move {
			let _ = anchor.set_parent(None);
			// only replies once the reparent is done, until then this would be a loop
			let _ = anchor.get_transform(anchor_ref.clone()).await;
			if let Some(containable) = containable {
				containable.detach();
			}
			let _ = spatial.set_parent(anchor_ref);
		});
	}
	fn put_down(&mut self) {
		let (spatial, spatial_ref) = (self.spatial.clone(), self.spatial_ref.clone());
		let (parent, containable) = (self.parent.clone(), self.containable.clone());
		let anchor = self.anchor.clone();
		self.hand_off(async move {
			let _ = spatial.set_parent(parent);
			if let Some(containable) = containable {
				containable.reparent().await;
			}
			// same as picking up, the other way around
			let _ = spatial.get_transform(spatial_ref.clone()).await;
			let _ = anchor.set_parent(spatial_ref.clone());
			let _ = anchor.set_transform(spatial_ref, Transform::IDENTITY);
		});
	}
	fn hand_off(&mut self, swap: impl Future<Output = ()> + Send + 'static) {
		let last = self.handoff.take();
		self.handoff = Some(tokio::spawn(async move {
			if let Some(last) = last {
				let _ = last.await;
			}
			swap.await;
		}));
	}
	fn move_to(&self, relative_to: SpatialRef, pos: Vec3, rot: Quat) {
		let _ = self.spatial.set_transform(
			relative_to,
			PartialTransform::from_translation_rotation(pos, rot),
		);
	}
}
impl UIElement for Grabbable {
	fn handle_events(&mut self) -> bool {
		let mut events_handled = false;
		let grabbable_events = self.handle_grabbable_events();
		events_handled |= grabbable_events;
		if let Some((poseable, _)) = &mut self.poseable
			&& let Some(transform) = poseable.try_recv()
			&& !self.grab_action.actor_acting()
		{
			events_handled = true;
			// scale shouldn't be changed by poseable anyway
			self.move_to(
				self.pose_space_ref.clone(),
				transform.translation.into(),
				transform.rotation.into(),
			);
		}
		events_handled
	}
}
impl Grabbable {
	fn handle_grabbable_events(&mut self) -> bool {
		if !self.input.handle_events() {
			return false;
		}
		let max_distance = self.settings.max_distance;
		self.grab_action.update(
			true,
			&self.input,
			|snap| match snap.input() {
				InputDataType::Hand { data } => {
					data.thumb.tip.distance < max_distance && data.index.tip.distance < max_distance
				}
				_ => snap.distance() < max_distance,
			},
			grab_pinch_interact,
		);

		let Some(actor) = self.grab_action.actor().cloned() else {
			if !matches!(std::mem::take(&mut self.state), GrabState::Idle) {
				self.put_down();
			}
			return true;
		};
		let input = GrabInput {
			pose: Affine3A::from_rotation_translation(
				snap_grab_rotation(&actor),
				snap_grab_position(&actor),
			),
			time: actor.time,
			actor_changed: self.grab_action.actor_changed(),
			pointer: match actor.input() {
				InputDataType::Pointer { data } => Some(PointerInput {
					mode: self.settings.pointer_mode,
					direction: data.direction().into(),
					scroll: (actor.datamap_vec2("scroll_continuous").y
						+ actor.datamap_vec2("scroll_discrete").y)
						* 0.01,
				}),
				_ => None,
			},
		};
		if let GrabState::Idle = self.state {
			self.pick_up();
		}
		let handed_off = self.handoff.as_ref().is_none_or(|h| h.is_finished());
		if let Some(pose) = self.state.update(input, handed_off) {
			let (_, rot, pos) = pose.to_scale_rotation_translation();
			self.move_to(self.anchor_ref.clone(), pos, rot);
		}
		true
	}
}
impl VisualDebug for Grabbable {
	fn set_debug(&mut self, settings: Option<crate::DebugSettings>) {
		if let Some(settings) = settings {
			let _ = self
				.root_lines
				.set_lines(axes(0.01, settings.line_thickness));
			// longer than the root's so you can tell them apart while they overlap
			let _ = self
				.anchor_lines
				.set_lines(axes(0.03, settings.line_thickness * 0.5));
			let content_lines = self.content_lines.clone();
			let spatial = self.spatial.clone();
			let spatial_ref = self.spatial_ref.clone();
			tokio::task::spawn(async move {
				if let Ok(Ok(bounds)) = spatial.get_bounding_box(spatial_ref).await {
					let _ = content_lines.set_lines(
						bounding_box(bounds)
							.into_iter()
							.map(|l| {
								l.color(settings.line_color)
									.thickness(settings.line_thickness)
							})
							.collect::<Vec<_>>(),
					);
				}
			});
		} else {
			let _ = self.content_lines.set_lines(vec![]);
			let _ = self.root_lines.set_lines(vec![]);
			let _ = self.anchor_lines.set_lines(vec![]);
		}
	}
}

fn snap_grab_position(snap: &InputSnapshot) -> Vec3 {
	match snap.input() {
		InputDataType::Pointer { data } => Vec3::from(data.pose.position),
		InputDataType::Hand { data } => Vec3::from(data.palm.pose.position),
		InputDataType::Tip { data } => Vec3::from(data.pose.position),
	}
}

fn snap_grab_rotation(snap: &InputSnapshot) -> Quat {
	match snap.input() {
		InputDataType::Pointer { data } => Quat::from(data.pose.orientation),
		InputDataType::Hand { data } => Quat::from(data.palm.pose.orientation),
		InputDataType::Tip { data } => Quat::from(data.pose.orientation),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use glam::EulerRot;

	fn pose(yaw: f32, pitch: f32, pos: [f32; 3]) -> Affine3A {
		Affine3A::from_rotation_translation(
			Quat::from_euler(EulerRot::YXZ, yaw, pitch, 0.0),
			pos.into(),
		)
	}
	fn hand(frame: usize) -> Affine3A {
		let t = frame as f32 / 90.0;
		pose(
			(0.7 * t).sin(),
			0.5 * (1.1 * t).sin(),
			[(1.7 * t).sin(), 0.3 * (2.3 * t).sin(), -0.5],
		)
	}
	fn time(frame: usize) -> Timestamp {
		Timestamp {
			seconds: frame as _,
			nanoseconds: 0,
		}
	}
	fn grab(frame: usize, pose: Affine3A) -> GrabInput {
		GrabInput {
			pose,
			time: time(frame),
			actor_changed: false,
			pointer: None,
		}
	}
	fn point(frame: usize, pose: Affine3A, mode: PointerMode, scroll: f32) -> GrabInput {
		GrabInput {
			pointer: Some(PointerInput {
				mode,
				direction: pose.transform_vector3(Vec3::NEG_Z),
				scroll,
			}),
			..grab(frame, pose)
		}
	}
	/// already picked up, waiting on frame 1
	fn starting() -> GrabState {
		let mut state = GrabState::default();
		let stale = pose(1.0, 1.0, [5000.0; 3]);
		assert!(state.update(grab(0, stale), false).is_none());
		state
	}
	#[track_caller]
	fn assert_near(a: Affine3A, b: Affine3A) {
		assert!(a.abs_diff_eq(b, 1e-4), "{a:?} != {b:?}");
	}

	#[test]
	fn grabbing_does_not_move_it() {
		let moved = starting().update(grab(1, hand(30)), true);
		assert_near(moved.unwrap(), Affine3A::IDENTITY);
	}

	#[test]
	fn waits_for_the_input_to_update() {
		let mut state = starting();
		assert!(state.update(grab(0, hand(0)), true).is_none());
		assert!(state.update(grab(1, hand(1)), true).is_some());
	}

	#[test]
	fn waits_on_the_new_hand_if_it_changes() {
		let mut state = starting();
		let other = GrabInput {
			actor_changed: true,
			..grab(1, hand(50))
		};
		assert!(state.update(other, true).is_none());
		assert!(state.update(grab(2, hand(51)), true).is_some());
	}

	#[test]
	fn waits_for_the_handoff() {
		let mut state = starting();
		assert!(state.update(grab(1, hand(1)), false).is_none());
		assert!(state.update(grab(1, hand(1)), true).is_none());
		assert!(state.update(grab(2, hand(2)), true).is_some());
	}

	#[test]
	fn follows_the_hand() {
		let mut state = starting();
		state.update(grab(1, hand(0)), true);
		let moved = state.update(grab(2, hand(40)), true).unwrap();
		assert_near(moved, hand(40) * hand(0).inverse());
	}

	#[test]
	fn changing_hands_does_not_move_it() {
		let mut state = starting();
		state.update(grab(1, hand(0)), true);
		let before = state.update(grab(2, hand(20)), true).unwrap();
		let other = GrabInput {
			actor_changed: true,
			..grab(3, pose(2.0, -0.5, [-3.0, 0.0, 1.0]))
		};
		assert_near(state.update(other, true).unwrap(), before);
	}

	#[test]
	fn move_mode_keeps_its_rotation() {
		let mut state = starting();
		for frame in 1..90 {
			let input = point(frame, hand(frame), PointerMode::Move, 0.0);
			let moved = state.update(input, true).unwrap();
			assert!(moved.matrix3.abs_diff_eq(glam::Mat3A::IDENTITY, 1e-4));
		}
	}

	#[test]
	fn align_mode_faces_along_the_pointer() {
		let pointer = pose(0.6, 0.3, [0.0; 3]);
		let moved = starting()
			.update(point(1, pointer, PointerMode::Align, 0.0), true)
			.unwrap();
		let along = pointer.transform_vector3(Vec3::NEG_Z);
		assert!(
			moved
				.transform_vector3(Vec3::NEG_Z)
				.abs_diff_eq(along, 1e-4)
		);
	}

	#[test]
	fn scrolling_pushes_along_the_pointer() {
		let pointer = pose(0.6, 0.3, [0.0, 0.0, 2.0]);
		let moved = starting()
			.update(point(1, pointer, PointerMode::Parent, 0.5), true)
			.unwrap();
		let along = pointer.transform_vector3(Vec3::NEG_Z);
		assert_near(moved, Affine3A::from_translation(along * 0.5));
	}

	/// flickers the grab and carries it 2km while it's let go, `late` input is a frame old
	/// so grabbing again can see some from before the anchor moved
	#[test]
	fn never_jumps_when_grabbed_again() {
		for (gap, late) in (1..30).flat_map(|gap| [(gap, false), (gap, true)]) {
			let mut offset = Affine3A::IDENTITY;
			let (mut object, mut anchor) = (hand(0), hand(0));
			let mut state = GrabState::default();
			let mut in_flight = grab(0, Affine3A::IDENTITY);
			for frame in 1..300 {
				let mut input = grab(frame, anchor.inverse() * offset * hand(frame));
				if late {
					std::mem::swap(&mut input, &mut in_flight);
				}
				if (100..100 + gap).contains(&frame) {
					state = GrabState::Idle;
					if frame == 100 {
						offset = Affine3A::from_translation(vec3(2000.0, 0.0, 0.0));
						object = offset * object;
					}
					anchor = object;
					continue;
				}
				let Some(pose) = state.update(input, true) else {
					continue;
				};
				let step = ((anchor * pose).translation - object.translation).length();
				object = anchor * pose;
				assert!(step < 0.05, "{step}m, gap {gap} late {late} frame {frame}");
			}
		}
	}
}
