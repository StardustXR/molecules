use tokio::sync::{Mutex, watch};

use std::sync::Arc;

use glam::{Quat, Vec3};
use gluon_ipc::Handler;
use stardust_xr_fusion::{
	client::{Client, ClientHandler},
	query::{QueryableExt, QueryableInterface, QueryableObject},
	spatial::{PartialTransform, Spatial, SpatialExt, SpatialInterface, SpatialRef, Transform},
	types::{Posef, QuatF, Vec3F},
};
use stardust_xr_molecules_protocols::transformable::{
	PoseableHandler, RotatableHandler, ScalableHandler, TransformableHandler, TranslatableHandler,
};
use tracing::error;

use crate::drop_handlers::AbortOnDrop;

pub mod protocol {
	pub use stardust_xr_molecules_protocols::transformable::*;
}

pub struct TransformableInterfaces {
	_transformable_node: Option<QueryableInterface>,
	_translatable_node: Option<QueryableInterface>,
	_rotatable_node: Option<QueryableInterface>,
	_scalable_node: Option<QueryableInterface>,
	_poseable_node: Option<QueryableInterface>,
	pending: watch::Sender<Option<Transform>>,
}
pub struct TransformableSpatialInterfaces {
	_task: AbortOnDrop,
}
impl TransformableSpatialInterfaces {
	pub async fn new(
		client: &Client<impl ClientHandler>,
		obj: &QueryableObject,
		spatial: &Spatial,
		translation: bool,
		rotation: bool,
		scale: bool,
	) -> Self {
		// TODO: remove these unwraps
		let spatial_ref = spatial.spatial_ref().await.unwrap();
		let (_, ref_space) = Spatial::new_floating(client, &spatial_ref, Transform::IDENTITY)
			.await
			.unwrap();
		Self::new_with_ref_space(
			client.spatial_interface(),
			obj,
			spatial,
			&ref_space,
			translation,
			rotation,
			scale,
		)
		.await
	}
	pub async fn new_with_ref_space(
		spatial_interface: &SpatialInterface,
		obj: &QueryableObject,
		spatial: &Spatial,
		reference_space: &SpatialRef,
		translation: bool,
		rotation: bool,
		scale: bool,
	) -> Self {
		// TODO: remove this unwrap
		let spatial_ref = spatial.spatial_ref().await.unwrap();
		let mut interfaces = TransformableInterfaces::new_with_interface(
			spatial_interface,
			obj,
			&spatial_ref,
			reference_space,
			translation,
			rotation,
			scale,
		)
		.await;
		let ref_space = reference_space.clone();
		let spatial = spatial.clone();
		let _task = tokio::spawn(async move {
			loop {
				let t = interfaces.recv().await;
				_ = spatial.set_transform(ref_space.clone(), t);
			}
		})
		.into();
		Self { _task }
	}
}

impl TransformableInterfaces {
	pub async fn new(
		client: &Client<impl ClientHandler>,
		obj: &QueryableObject,
		spatial: &SpatialRef,
		reference_space: &SpatialRef,
		translation: bool,
		rotation: bool,
		scale: bool,
	) -> Self {
		Self::new_with_interface(
			client.spatial_interface(),
			obj,
			spatial,
			reference_space,
			translation,
			rotation,
			scale,
		)
		.await
	}
	pub fn try_recv(&mut self) -> Option<Transform> {
		self.pending.send_replace(None)
	}
	pub async fn recv(&mut self) -> Transform {
		let _ = self.pending.subscribe().wait_for(Option::is_some).await;
		// only try_recv and this empty it, and both need &mut self
		self.pending.send_replace(None).unwrap()
	}
	pub async fn new_with_interface(
		spatial_interface: &SpatialInterface,
		obj: &QueryableObject,
		spatial: &SpatialRef,
		reference_space: &SpatialRef,
		translation: bool,
		rotation: bool,
		scale: bool,
	) -> Self {
		let core = TransformableCore {
			pending: watch::Sender::new(None),
			write_order: Arc::default(),
			target_spatial: spatial.clone(),
			reference_space: reference_space.clone(),
			si: spatial_interface.clone(),
		};
		// let _transformable_node = todo!();
		let _transformable_node = if translation
			&& rotation
			&& scale
			&& let Ok(v) = TransformableInner(core.clone()).to_service()
			&& let Ok(v) = QueryableExt::add_interface(obj, v.proxy())
				.await
				.inspect_err(|err| error!("failed to create Transformable node: {err}"))
		{
			Some(v)
		} else {
			None
		};
		let _translatable_node = if translation
			&& rotation
			&& scale
			&& let Ok(v) = TranslatableInner(core.clone()).to_service()
			&& let Ok(v) = QueryableExt::add_interface(obj, v.proxy())
				.await
				.inspect_err(|err| error!("failed to create Translatable node: {err}"))
		{
			Some(v)
		} else {
			None
		};
		let _rotatable_node = if rotation
			&& let Ok(v) = RotatableInner(core.clone()).to_service()
			&& let Ok(v) = QueryableExt::add_interface(obj, v.proxy())
				.await
				.inspect_err(|err| error!("failed to create Rotatable node: {err}"))
		{
			Some(v)
		} else {
			None
		};
		let _scalable_node = if scale
			&& let Ok(v) = ScalableInner(core.clone()).to_service()
			&& let Ok(v) = QueryableExt::add_interface(obj, v.proxy())
				.await
				.inspect_err(|err| error!("failed to create Scalable node: {err}"))
		{
			Some(v)
		} else {
			None
		};
		let _poseable_node = if translation
			&& rotation
			&& let Ok(v) = PoseableInner(core.clone()).to_service()
			&& let Ok(v) = QueryableExt::add_interface(obj, v.proxy())
				.await
				.inspect_err(|err| error!("failed to create Poseable node: {err}"))
		{
			Some(v)
		} else {
			None
		};
		Self {
			_transformable_node,
			_translatable_node,
			_rotatable_node,
			_scalable_node,
			_poseable_node,
			pending: core.pending,
		}
	}
}

#[derive(Debug, Clone)]
struct TransformableCore {
	pending: watch::Sender<Option<Transform>>,
	/// keeps offsets from reading the same pose and losing one
	write_order: Arc<Mutex<()>>,
	target_spatial: SpatialRef,
	reference_space: SpatialRef,
	si: SpatialInterface,
}
impl TransformableCore {
	/// where the reference is in the reference space, and where the target is in the reference
	async fn locate(&self, reference: SpatialRef) -> Option<(Transform, Transform)> {
		let v = self
			.si
			.get_transform(self.reference_space.clone(), reference)
			.await
			.ok()?
			.ok()?;
		let pending = *self.pending.borrow();
		let transform = match pending {
			Some(t) => t,
			None => self
				.si
				.get_transform(self.reference_space.clone(), self.target_spatial.clone())
				.await
				.ok()?
				.ok()?,
		};
		Some((v, v.inverse() * transform))
	}
	async fn offset(&self, reference: SpatialRef, offset: PartialTransform) {
		let _order = self.write_order.lock().await;
		let Some((v, current)) = self.locate(reference).await else {
			return;
		};
		let transform = v * Transform {
			translation: (Vec3::from(current.translation)
				+ offset.translation.map_or(Vec3::ZERO, Vec3::from))
			.into(),
			rotation: (offset.rotation.map_or(Quat::IDENTITY, Quat::from)
				* Quat::from(current.rotation))
			.into(),
			scale: (Vec3::from(current.scale) * offset.scale.map_or(Vec3::ONE, Vec3::from)).into(),
		};
		self.pending.send_replace(Some(transform));
	}
	async fn set(&self, reference: SpatialRef, transform: PartialTransform) {
		let _order = self.write_order.lock().await;
		let Some((v, current)) = self.locate(reference).await else {
			return;
		};
		let transform = v * Transform {
			translation: transform.translation.unwrap_or(current.translation),
			rotation: transform.rotation.unwrap_or(current.rotation),
			scale: transform.scale.unwrap_or(current.scale),
		};
		self.pending.send_replace(Some(transform));
	}
}

macro_rules! transformable {
	($name:ident, $trait:ident, $type:ty, $offset_name:ident,$set_name:ident, $convert:expr) => {
		#[derive(Handler)]
		struct $name(TransformableCore);
		impl $trait for $name {
			fn $offset_name(
				&self,
				_ctx: gluon_ipc::Context,
				reference: SpatialRef,
				offset_transform: $type,
			) -> impl Future<Output = ()> {
				self.0.offset(reference, ($convert)(offset_transform))
			}

			fn $set_name(
				&self,
				_ctx: gluon_ipc::Context,
				reference: SpatialRef,
				transform: $type,
			) -> impl Future<Output = ()> {
				self.0.set(reference, $convert(transform))
			}
		}
	};
}
transformable!(
	TransformableInner,
	TransformableHandler,
	PartialTransform,
	offset_transform,
	set_transform,
	|v| v
);
transformable!(
	TranslatableInner,
	TranslatableHandler,
	Vec3F,
	offset_translation,
	set_translation,
	PartialTransform::from_translation
);
transformable!(
	RotatableInner,
	RotatableHandler,
	QuatF,
	offset_rotation,
	set_rotation,
	PartialTransform::from_rotation
);
transformable!(
	ScalableInner,
	ScalableHandler,
	Vec3F,
	offset_scale,
	set_scale,
	PartialTransform::from_scale
);
transformable!(
	PoseableInner,
	PoseableHandler,
	Posef,
	offset_pose,
	set_pose,
	|pose: Posef| PartialTransform::from_translation_rotation(pose.position, pose.orientation)
);
