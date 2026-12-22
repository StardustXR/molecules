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
	spatial::{Spatial, SpatialExt, SpatialRef, Transform},
	suis::InputDataType,
};
use std::{f32::consts::PI, sync::Arc};
use tracing::debug;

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

pub struct Grabbable {
	parent: SpatialRef,
	content_parent: Spatial,
	field: Field,
	input: InputQueue,
	grab_action: SingleAction,

	content_lines: Lines,
	root_lines: Lines,
	pub settings: GrabbableSettings,

	relative_transform: Affine3A,
	pose: Affine3A,

	containable: Option<ContainableState>,
	poseable: Option<(TransformableInterfaces, QueryableObject)>,
}
struct ContainableState {
	containable: Arc<Containable>,
	anchor_ref: SpatialRef,
}
impl Grabbable {
	pub async fn new<H: ClientHandler>(
		client: &Client<H>,
		parent: SpatialRef,
		content_transform: Transform,
		field: Field,
		settings: GrabbableSettings,
	) -> Result<Self> {
		let (content_parent, content_parent_ref) =
			Spatial::new(client, &parent, content_transform).await?;

		let containable = if settings.containable {
			let (anchor, anchor_ref) = Spatial::new(client, &parent, Transform::IDENTITY).await?;
			let containable = Arc::new(
				Containable::new(
					client,
					anchor.clone(),
					parent.clone(),
					content_parent_ref.clone(),
					Containable::eval_innermost_container,
				)
				.await?,
			);
			content_parent.set_parent(anchor_ref.clone())?;
			Some(ContainableState {
				containable,
				anchor_ref,
			})
		} else {
			None
		};
		let pose_space = if let Some(containable) = &containable {
			&containable.anchor_ref
		} else {
			&parent
		};
		let input = InputQueue::new(
			client,
			content_parent.clone(),
			field.clone(),
			pose_space.clone(),
		)
		.await?;
		let content_lines = Lines::new(client, &content_parent, vec![]).await?;
		let root_lines = Lines::new(client, &content_parent, vec![]).await?;

		if let Some(containable) = containable.as_ref() {
			containable.containable.set_auto_reparent(false);
		}
		let poseable = if settings.poseable {
			let queryable =
				QueryableObject::new(client, content_parent.clone(), field.clone()).await?;
			Some((
				TransformableInterfaces::new(
					client,
					&queryable,
					&content_parent_ref,
					pose_space,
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
		let pose = Affine3A::from_scale_rotation_translation(
			content_transform.scale.into(),
			content_transform.rotation.into(),
			content_transform.translation.into(),
		);
		Ok(Grabbable {
			parent,
			content_parent,
			field,
			input,
			grab_action: SingleAction::default(),
			content_lines,
			root_lines,
			settings,
			relative_transform: Affine3A::IDENTITY,
			pose,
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
	pub fn content_parent(&self) -> &Spatial {
		&self.content_parent
	}

	/// the reference space that poses are relative to, an internal anchor if containable is
	/// enabled, and the parent otherwise
	pub fn pose_ref_space(&self) -> &SpatialRef {
		if let Some(containable) = &self.containable {
			&containable.anchor_ref
		} else {
			&self.parent
		}
	}
	/// this pose is relative to the spatial returned by [`Self::pose_ref_space`]
	pub fn pose(&self) -> (Vec3, Quat) {
		let (_, rot, pos) = self.pose.to_scale_rotation_translation();
		(pos, rot)
	}
	/// this pose is relative to the spatial returned by [`Self::pose_ref_space`]
	pub fn set_pose(&mut self, pos: Vec3, rot: Quat) {
		self.pose = Affine3A::from_rotation_translation(rot, pos);
		let _ = self.content_parent.set_transform(
			self.pose_ref_space().clone(),
			Transform::from_translation_rotation(pos, rot),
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
			&& !self.grab_action().actor_acting()
		{
			events_handled = true;
			// scale shouldn't be changed by poseable anyway
			self.set_pose(transform.translation.into(), transform.rotation.into());
		}
		if grabbable_events
			&& self.grab_action().actor_stopped()
			&& let Some(containable) = self.containable.as_ref().map(|c| c.containable.clone())
		{
			tokio::spawn(async move {
				containable.clone().reparent().await;
			});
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

		let start_grabbing = self.grab_action.actor_started();
		if start_grabbing || self.grab_action.actor_changed() {
			let actor = self.grab_action.actor().unwrap();
			let grab_position = snap_grab_position(actor);
			let grab_rotation = snap_grab_rotation(actor);
			let grab_pose = Affine3A::from_rotation_translation(grab_rotation, grab_position);
			self.relative_transform = grab_pose.inverse() * self.pose;
		}

		if let Some(actor) = self.grab_action.actor().cloned() {
			if matches!(actor.input(), InputDataType::Pointer { .. }) {
				let scroll_amount = actor.datamap_vec2("scroll_continuous").y * 0.01
					+ actor.datamap_vec2("scroll_discrete").y * 0.01;
				let offset = Affine3A::from_translation(vec3(0.0, 0.0, -scroll_amount));
				self.relative_transform = offset * self.relative_transform;
			}

			let grab_position = snap_grab_position(&actor);
			let grab_rotation = snap_grab_rotation(&actor);
			let current_grab_pose =
				Affine3A::from_rotation_translation(grab_rotation, grab_position);

			self.pose = match (actor.input(), self.settings.pointer_mode) {
				(InputDataType::Pointer { data }, PointerMode::Align) => {
					let parent_pose = current_grab_pose * self.relative_transform;
					let (_, _, parent_translation) = parent_pose.to_scale_rotation_translation();
					let swing_rotation = swing_direction(Vec3::from(data.direction()));
					Affine3A::from_rotation_translation(swing_rotation, parent_translation)
				}
				(InputDataType::Pointer { .. }, PointerMode::Move) => {
					let parent_pose = current_grab_pose * self.relative_transform;
					let offset_rotation = parent_pose.to_scale_rotation_translation().1
						* self.pose.to_scale_rotation_translation().1.inverse();
					parent_pose * Affine3A::from_quat(offset_rotation.inverse())
				}
				_ => current_grab_pose * self.relative_transform,
			};

			let (_, new_rotation, new_position) = self.pose.to_scale_rotation_translation();
			let _ = self.content_parent.set_transform(
				self.pose_ref_space().clone(),
				Transform::from_translation_rotation(new_position, new_rotation),
			);
		}

		if start_grabbing {
			debug!("Started grabbing");
		}

		if self.grab_action.actor_stopped() {
			debug!("Stopped grabbing");
			self.relative_transform = Affine3A::IDENTITY;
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
			let content_lines = self.content_lines.clone();
			let content_parent = self.content_parent.clone();
			tokio::task::spawn(async move {
				let Ok(content_parent_ref) = content_parent.spatial_ref().await else {
					return;
				};
				if let Ok(Ok(bounds)) = content_parent.get_bounding_box(content_parent_ref).await {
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
