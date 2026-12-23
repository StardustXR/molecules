use gluon_ipc::{Interface, Node, RefExt};
use rustc_hash::FxHashMap;
use stardust_xr_fusion::{
	Result,
	client::{Client, ClientHandler},
	fields::{FieldRef, FieldSample},
	query::{
		InterfaceDependency, QueriedInterface, QueryableId, QueryableInterface, QueryableObject,
	},
	spatial::{Spatial, SpatialRef},
	spatial_query::{
		Point, PointsQuery, PointsQueryHandle, PointsQueryHandler, PointsQueryHandlerHandler,
	},
};
use stardust_xr_molecules_protocols::container::{self, ContainerHandler};
use std::sync::{
	OnceLock,
	atomic::{AtomicBool, Ordering},
};
use tokio::sync::Mutex;

#[derive(gluon_ipc::Handler)]
pub struct Container(OnceLock<QueryableInterface>);
impl ContainerHandler for Container {}
impl Container {
	pub async fn new(queryable: &QueryableObject) -> Result<Node<Self>> {
		let (node, interface) = container::Container::new_node(Container(OnceLock::default()))?;
		let _ = node.handler().0.set(
			queryable
				.add_interface(&interface, container::Container::ID)
				.await??,
		);
		Ok(node)
	}
}

#[allow(unused)]
pub struct Containable(Node<ContainableInner>, PointsQueryHandle);
impl Containable {
	pub async fn new<H: ClientHandler>(
		client: &Client<H>,
		containable_spatial: Spatial,
		original_parent: impl Into<Option<SpatialRef>>,
		reference_space: SpatialRef,
		evaluator: impl Fn(&Containers) -> Option<SpatialRef> + Send + Sync + 'static,
	) -> Result<Self> {
		let (containable, containable_ref) = PointsQueryHandler::new_node(ContainableInner {
			original_parent: original_parent.into(),
			spatial: containable_spatial,
			evaluator: Box::new(evaluator),
			current_container: std::sync::Mutex::new(None),
			auto_reparent: AtomicBool::new(true),
			containers: Mutex::new(FxHashMap::default()),
		})?;
		let query = client
			.spatial_query_interface()
			.points_query(PointsQuery {
				handler: containable_ref.into_proxy(),
				interfaces: vec![InterfaceDependency {
					id: container::Container::ID.to_string(),
					optional: false,
				}],
				reference_spatial: reference_space,
				points: vec![Point {
					point: [0.0; 3].into(),
					margin: 0.0,
				}],
			})
			.await??;

		Ok(Containable(containable, query))
	}

	/// when off, entering and leaving containers just gets tracked and you pick the
	/// moment to act on it with [`Containable::reparent`]
	pub fn set_auto_reparent(&self, auto: bool) {
		self.0.auto_reparent.store(auto, Ordering::Relaxed);
	}
	pub async fn reparent(&self) {
		self.0.reparent().await;
	}
	/// call this when you've reparented the spatial yourself, so it isn't thought to still be
	/// in the container it was in
	pub fn detach(&self) {
		self.0.current_container.lock().unwrap().take();
	}
	/// the tightest container the point is actually inside of, the default pick for a [`Containable`]
	pub fn eval_innermost_container(containers: &Containers) -> Option<SpatialRef> {
        containers
			.values()
			.filter(|(sample, _)| sample.distance < 0.0)
			.max_by(|(a, _), (b, _)| a.distance.total_cmp(&b.distance))
			.map(|(_, spatial)| spatial.clone())
	}
}

type Containers = FxHashMap<QueryableId, (FieldSample, SpatialRef)>;
type Evaluator = Box<dyn Fn(&Containers) -> Option<SpatialRef> + Send + Sync>;

#[derive(gluon_ipc::Handler)]
struct ContainableInner {
	/// none means it was floating
	original_parent: Option<SpatialRef>,
	spatial: Spatial,
	evaluator: Evaluator,
	current_container: std::sync::Mutex<Option<SpatialRef>>,
	auto_reparent: AtomicBool,
	containers: Mutex<FxHashMap<QueryableId, (FieldSample, SpatialRef)>>,
}
impl ContainableInner {
	async fn attempt_reparent(&self) {
		if self.auto_reparent.load(Ordering::Relaxed) {
			self.reparent().await;
		}
	}

	async fn reparent(&self) {
		let containers = self.containers.lock().await;
		let mut current_container = self.current_container.lock().unwrap();
		let target_spatial = (self.evaluator)(&containers);
		if target_spatial.as_ref() != current_container.as_ref() {
			let new_spatial = target_spatial
				.clone()
				.or_else(|| self.original_parent.clone());
			let _ = self.spatial.set_parent(new_spatial);
			*current_container = target_spatial;
		}
	}
}
impl PointsQueryHandlerHandler for ContainableInner {
	async fn entered(
		&self,
		_ctx: gluon_ipc::Context,
		id: QueryableId,
		_field: FieldRef,
		spatial: SpatialRef,
		_interfaces: Vec<QueriedInterface>,
		spatial_info: FieldSample,
	) {
		self.containers
			.lock()
			.await
			.insert(id, (spatial_info, spatial));
		self.attempt_reparent().await;
	}

	async fn interfaces_changed(
		&self,
		_ctx: gluon_ipc::Context,
		_obj: QueryableId,
		_interfaces: Vec<QueriedInterface>,
	) {
	}

	async fn moved(&self, _ctx: gluon_ipc::Context, id: QueryableId, spatial_info: FieldSample) {
		let mut containers_guard = self.containers.lock().await;
		let Some(container) = containers_guard.get_mut(&id) else {
			return;
		};
		container.0 = spatial_info;
		drop(containers_guard);
		self.attempt_reparent().await;
	}

	async fn left(&self, _ctx: gluon_ipc::Context, id: QueryableId) {
		let left = self
			.containers
			.lock()
			.await
			.remove(&id)
			.map(|(_, spatial)| spatial);
		// losing the container we're actually in can't wait on auto_reparent, there's
		// nothing left to hold onto
		if left.is_some() && *self.current_container.lock().unwrap() == left {
			self.reparent().await;
		} else {
			self.attempt_reparent().await;
		}
	}
}
