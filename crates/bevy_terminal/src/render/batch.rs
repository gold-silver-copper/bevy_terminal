//! Retained-state synchronization and render scheduling.

mod constraint;
mod gpu;
pub(super) mod metrics;
#[rustfmt::skip]
mod nerd_font;
mod quad;
mod scene;
mod shaping;
mod sprite;
use gpu::{extract_batch_scenes, init_batch_pipelines, load_shader, render_batch_scenes};
use metrics::{RasterMetrics, initial_raster, measure_advance, refine_metrics};
use quad::QuadInstance;
use scene::{Repaint, RowStates, SceneInput, SceneScratch, build_scene};
use shaping::{AtlasUpload, ShapeCaches, UnifiedGlyphAtlas};

use std::{
    any::TypeId,
    fmt,
    marker::PhantomData,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

#[cfg(feature = "timings")]
use bevy::platform::time::Instant;

use bevy::{
    asset::{AssetId, RenderAssetUsages},
    ecs::{component::RequiredComponentsError, entity_disabling::Disabled, query::Allow},
    image::ImageSampler,
    platform::collections::{HashMap, HashSet},
    prelude::*,
    render::{
        ExtractSchedule, RenderApp, RenderStartup,
        render_resource::{Extent3d, TextureDimension, TextureFormat, TextureUsages},
        renderer::{RenderDevice, RenderGraph, RenderGraphSystems},
    },
    text::{
        FontAtlasSet, FontCx, LayoutCx, ScaleCx, TextError, TextPipeline,
        load_font_assets_into_font_collection,
    },
};

use super::{
    CellGeometry, Face, Palette, ResolvedStyle, TerminalFailure, TerminalGeometry,
    TerminalRenderConfig, TerminalSource, TerminalStats, TerminalStatus, TerminalTexture,
    text_font, visible_cursor,
};
use crate::{
    grid::TerminalGrid,
    scene::{CellPosition, GridSize, StyleFlags},
};

/// The terminal texture format: the shader emits linear colors and the sRGB
/// target encodes them, so the image is display-ready for UI, sprites and 3D
/// materials and dark tones do not band in 8-bit storage.
const TARGET_FORMAT: TextureFormat = TextureFormat::Rgba8UnormSrgb;
const GLYPH_FORMAT: TextureFormat = TextureFormat::Rgba8UnormSrgb;
/// The largest a terminal's glyph atlas grows.
const GLYPH_ATLAS_SIZE: u32 = 2048;

/// Installs the terminal renderer and draws every [`TerminalGrid`] entity.
///
/// Glyphs are shaped and rasterized by Bevy text. Each terminal is represented
/// by compact GPU quad instances drawn into its own renderer-owned texture;
/// GPU pipelines and scratch buffers are shared between terminals. Adding it
/// more than once, after a [`TerminalSourcePlugin`] added it, or before
/// Bevy's render plugin, is harmless.
#[derive(Clone, Copy, Debug, Default)]
pub struct TerminalPlugin;

impl Plugin for TerminalPlugin {
    fn build(&self, app: &mut App) {
        if app.world().contains_resource::<SceneQueue>() {
            return;
        }
        app.init_resource::<FontCatalog>()
            .init_resource::<SceneQueue>()
            .configure_sets(
                PostUpdate,
                super::TerminalSystems::Sync.after(load_font_assets_into_font_collection),
            )
            .configure_sets(
                PostUpdate,
                super::TerminalSystems::Build.in_set(super::TerminalSystems::Sync),
            )
            .add_systems(
                PostUpdate,
                refresh_font_catalog.in_set(super::TerminalSystems::Sync),
            )
            .add_observer(reenable_terminal);
        register_source::<TerminalGrid>(app);
    }

    /// Sets the render world up once every plugin is built, so it does not
    /// matter whether Bevy's render plugin was added before this one.
    fn finish(&self, app: &mut App) {
        let Some(device) = app
            .world()
            .get_resource::<SceneQueue>()
            .map(|queue| Arc::clone(&queue.device))
        else {
            return;
        };
        if app
            .get_sub_app(RenderApp)
            .is_none_or(|render| render.world().contains_resource::<PendingBatchScenes>())
        {
            return;
        }
        load_shader(app);
        let Some(render_app) = app.get_sub_app_mut(RenderApp) else {
            return;
        };
        render_app
            .init_resource::<PendingBatchScenes>()
            .insert_resource(gpu::DeviceGeneration(device))
            .add_systems(RenderStartup, init_batch_pipelines)
            .add_systems(ExtractSchedule, extract_batch_scenes)
            // Terminal textures are drawn first, so cameras sample this
            // frame's content.
            .add_systems(
                RenderGraph,
                render_batch_scenes.in_set(RenderGraphSystems::Begin),
            );
    }

    fn is_unique(&self) -> bool {
        false
    }
}

/// Draws every entity with the [`TerminalSource`] `S`, as
/// [`TerminalPlugin`] does for [`TerminalGrid`]. Adds the `TerminalPlugin`
/// if it is missing.
pub struct TerminalSourcePlugin<S>(PhantomData<fn() -> S>);

impl<S> Default for TerminalSourcePlugin<S> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

impl<S> Clone for TerminalSourcePlugin<S> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<S> Copy for TerminalSourcePlugin<S> {}

impl<S> fmt::Debug for TerminalSourcePlugin<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("TerminalSourcePlugin")
            .field(&std::any::type_name::<S>())
            .finish()
    }
}

impl<S: TerminalSource> Plugin for TerminalSourcePlugin<S> {
    fn build(&self, app: &mut App) {
        app.add_plugins(TerminalPlugin);
        register_source::<S>(app);
    }

    fn is_unique(&self) -> bool {
        false
    }
}

/// The sources registered, so that adding a source's plugin twice (as two
/// plugins that each need it do) registers it once.
#[derive(Resource, Default)]
struct RegisteredSources(HashSet<TypeId>);

fn register_source<S: TerminalSource>(app: &mut App) {
    let mut registered = app
        .world_mut()
        .get_resource_or_insert_with(RegisteredSources::default);
    if !registered.0.insert(TypeId::of::<S>()) {
        return;
    }
    if let Err(RequiredComponentsError::ArchetypeExists(_)) = app
        .world_mut()
        .try_register_required_components::<S, TerminalRenderConfig>()
    {
        warn!(
            source = std::any::type_name::<S>(),
            "bevy_terminal: terminal source was spawned before its plugin was added; \
             existing entities without TerminalRenderConfig will not render"
        );
    }
    app.add_observer(initialize_terminal::<S>)
        .add_observer(release_terminal::<S>)
        .add_systems(
            PostUpdate,
            sync_terminals::<S>
                .in_set(super::TerminalSystems::Build)
                .after(refresh_font_catalog),
        );
}

/// Drops the renderer's components when a terminal stops rendering (its
/// source is removed or the entity despawned), and has the render world drop
/// its scene and free its atlas.
fn release_terminal<S: TerminalSource>(
    remove: On<Remove<S>>,
    states: Query<&BatchMainState, Allow<Disabled>>,
    mut queue: ResMut<SceneQueue>,
    mut commands: Commands,
) {
    let Ok(state) = states.get(remove.entity) else {
        return;
    };
    if state.source != TypeId::of::<S>() {
        return;
    }
    queue.release(state.output.id(), state.glyph_atlas.id);
    commands
        .entity(remove.entity)
        .try_remove::<(BatchMainState, TerminalTexture, TerminalStats)>();
}

/// A terminal that was disabled missed what changed meanwhile: its
/// configuration is compared and its fonts measured again. Only Bevy's own
/// `Disabled` is followed, not other disabling components.
fn reenable_terminal(
    remove: On<Remove<Disabled>>,
    mut states: Query<&mut BatchMainState, Allow<Disabled>>,
) {
    if let Ok(mut state) = states.get_mut(remove.entity) {
        state.last_config = None;
    }
}

/// Everything the sync system touches on a terminal entity.
type TerminalQuery<'w, S> = (
    Entity,
    Ref<'w, S>,
    Ref<'w, TerminalRenderConfig>,
    &'w mut BatchMainState,
    &'w mut TerminalTexture,
    &'w mut TerminalStats,
);

/// A terminal's parts besides its source, as [`sync_entity`] takes them.
type TerminalParts<'w> = (
    Entity,
    Ref<'w, TerminalRenderConfig>,
    Mut<'w, BatchMainState>,
    Mut<'w, TerminalTexture>,
    Mut<'w, TerminalStats>,
);

/// Bevy's text resources, required for shaping and measurement. They are
/// borrowed mutably (which marks them changed) only by terminals that
/// measure or shape, never by idle ones.
#[derive(bevy::ecs::system::SystemParam)]
struct TextResources<'w> {
    fonts: Res<'w, Assets<Font>>,
    images: ResMut<'w, Assets<Image>>,
    text_pipeline: ResMut<'w, TextPipeline>,
    font_atlas_set: ResMut<'w, FontAtlasSet>,
    font_cx: ResMut<'w, FontCx>,
    layout_cx: ResMut<'w, LayoutCx>,
    scale_cx: ResMut<'w, ScaleCx>,
}

/// Why a terminal's text could not be measured or shaped. It is formatted
/// only when logged, and a repeated failure is logged once.
#[derive(Debug, PartialEq)]
enum ShapingFailure {
    /// The regular font's advance could not be measured.
    Advance {
        font: FontSource,
        error: metrics::AdvanceError,
    },
    /// Bevy's text layout of a run failed.
    Layout { font: FontSource, error: TextError },
    /// Rasterizing a run into Bevy's font atlases failed.
    Rasterization { font: FontSource, error: TextError },
    /// A shaped glyph's Bevy font atlas was missing.
    AtlasUnavailable { fonts: Box<super::FontFaces> },
}

impl std::fmt::Display for ShapingFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Advance { font, error } => write!(f, "advance measurement for {font:?}: {error}"),
            Self::Layout { font, error } => write!(f, "layout for {font:?}: {error}"),
            Self::Rasterization { font, error } => {
                write!(f, "rasterization for {font:?}: {error}")
            }
            Self::AtlasUnavailable { fonts } => write!(f, "glyph atlas unavailable for {fonts:?}"),
        }
    }
}

/// Why a terminal cannot draw this update.
#[derive(Debug, PartialEq)]
enum SyncError {
    /// It waits for its fonts.
    Loading,
    /// It cannot be drawn for this reason.
    Failed(TerminalFailure),
    /// Its text could not be measured or shaped.
    Shaping(ShapingFailure),
}

impl From<TerminalFailure> for SyncError {
    fn from(failure: TerminalFailure) -> Self {
        Self::Failed(failure)
    }
}

impl From<ShapingFailure> for SyncError {
    fn from(failure: ShapingFailure) -> Self {
        Self::Shaping(failure)
    }
}

struct TextContext<'a> {
    /// The first failure of this update.
    failure: Option<ShapingFailure>,
    fonts: &'a Assets<Font>,
    images: &'a mut Assets<Image>,
    text_pipeline: &'a mut TextPipeline,
    font_atlas_set: &'a mut FontAtlasSet,
    font_cx: &'a mut FontCx,
    layout_cx: &'a mut LayoutCx,
    scale_cx: &'a mut ScaleCx,
}

impl TextResources<'_> {
    fn context(&mut self) -> TextContext<'_> {
        TextContext {
            failure: None,
            fonts: &self.fonts,
            images: &mut self.images,
            text_pipeline: &mut self.text_pipeline,
            font_atlas_set: &mut self.font_atlas_set,
            font_cx: &mut self.font_cx,
            layout_cx: &mut self.layout_cx,
            scale_cx: &mut self.scale_cx,
        }
    }
}

/// Gives a terminal its texture, statistics and renderer state as soon as
/// its source is added.
fn initialize_terminal<S: TerminalSource>(add: On<Add<S>>, mut commands: Commands) {
    let source = TypeId::of::<S>();
    let source_name = std::any::type_name::<S>();
    // Claim ownership inside the queued entity command so two `Add` observers
    // firing on the same `spawn((SourceA, SourceB))` bundle cannot race or
    // clobber each other's texture. An entity despawned before the command
    // runs needs no terminal.
    commands
        .entity(add.entity)
        .queue_silenced(move |mut entity: EntityWorldMut| {
            // Nor does one whose source was removed before it runs.
            if !(entity.contains::<S>() && entity.contains::<TerminalRenderConfig>()) {
                return;
            }
            if entity.contains::<BatchMainState>() {
                warn!(
                    entity = ?entity.id(),
                    source = source_name,
                    "bevy_terminal: entity already has a registered terminal source; ignoring additional source"
                );
                return;
            }
            // A placeholder: the first scene sizes the image to its geometry.
            let output = entity.world_scope(|world| {
                world
                    .get_resource_mut::<Assets<Image>>()
                    .map(|mut images| images.add(make_target_image(UVec2::ONE)))
            });
            let Some(output) = output else {
                return;
            };
            entity.insert((
                TerminalTexture {
                    status: TerminalStatus::Loading,
                    image: output.clone(),
                    cell: None,
                },
                BatchMainState::new(source, output),
                TerminalStats::default(),
            ));
        });
}

fn texture_limit(device: Option<&RenderDevice>) -> u32 {
    device.map_or(8192, |device| device.limits().max_texture_dimension_2d)
}

fn terminal_pixel_size(size: GridSize, raster: &RasterMetrics) -> UVec2 {
    UVec2::new(
        (f32::from(size.width) * raster.cell_size.x)
            .round()
            .max(1.0) as u32,
        (f32::from(size.height) * raster.cell_size.y)
            .round()
            .max(1.0) as u32,
    )
}

fn make_target_image(size: UVec2) -> Image {
    let mut image = Image::new_uninit(
        Extent3d {
            width: size.x,
            height: size.y,
            depth_or_array_layers: 1,
        },
        TextureDimension::D2,
        TARGET_FORMAT,
        RenderAssetUsages::RENDER_WORLD,
    );
    image.texture_descriptor.usage =
        TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING | TextureUsages::COPY_SRC;
    // The terminal is rasterized at its final physical resolution. Filtering it again in the UI
    // presentation stage softens glyph edges and can open seams between adjacent glyph cells.
    image.sampler = ImageSampler::nearest();
    image
}

fn resolve_raster_scale(requested: f32) -> f32 {
    if requested.is_finite() && requested > 0.0 {
        requested.clamp(0.25, 8.0)
    } else {
        1.0
    }
}

#[derive(Component)]
struct BatchMainState {
    /// The registered [`TerminalSource`] type that owns this entity's texture.
    source: TypeId,
    output: Handle<Image>,
    fonts: FontUse,
    /// The failure last logged, so a repeated one is not logged again.
    last_failure: Option<ShapingFailure>,
    /// The effective configuration last synced.
    last_config: Option<TerminalRenderConfig>,
    /// The configured theme, resolved once per configuration change.
    palette: Palette,
    measure: FontMeasurement,
    /// What the last scene drew.
    retained: Retained,
    submissions: Submissions,
    shapes: ShapeCaches,
    glyph_atlas: UnifiedGlyphAtlas,
    scratch: SceneScratch,
    /// The rows the next scene repaints, reused between scenes.
    repaint_rows: Vec<u16>,
    /// The render device (`SceneQueue::device`) the atlas and output were
    /// drawn on.
    device: u64,
}

/// The fonts a terminal's configuration names, walked once per font change.
#[derive(Default)]
struct FontUse {
    /// Font asset ids in use (also inside [`FontSource::List`] fallbacks), to
    /// scope re-measurement to this terminal's own fonts.
    ids: Vec<AssetId<Font>>,
    /// Whether a face is a family rather than a handle, which any registered
    /// font may come to resolve.
    named: bool,
    /// Whether every handle font above is registered with the font context.
    ready: bool,
}

impl FontUse {
    fn of(faces: &super::FontFaces) -> Self {
        let mut fonts = Self::default();
        for source in std::iter::once(&faces.regular)
            .chain(faces.bold.iter())
            .chain(faces.italic.iter())
            .chain(faces.bold_italic.iter())
            .flat_map(FontSource::flatten)
        {
            match source {
                FontSource::Handle(handle) if !fonts.ids.contains(&handle.id()) => {
                    fonts.ids.push(handle.id());
                }
                FontSource::Handle(_) => {}
                _ => fonts.named = true,
            }
        }
        fonts
    }
}

/// What measuring a terminal's fonts produced. It is reset the moment the
/// fonts or the configuration that shapes them change, so nothing measured
/// for other inputs outlives an update that fails before measuring again.
#[derive(Default)]
struct FontMeasurement {
    /// Advance of the regular font at the probe size; `None` until measured.
    advance: Option<f32>,
    /// The raster metrics the shape cache and atlas hold glyphs for; `None`
    /// until refined and after invalidation.
    raster: Option<RasterMetrics>,
}

/// What a terminal's last scene drew.
#[derive(Default)]
struct Retained {
    /// The grid state drawn; `None` when the next scene must repaint
    /// everything.
    drawn: Option<Drawn>,
    /// How far each drawn row's ink reaches, and which rows blink.
    rows: RowStates,
    /// The blink phases drawn.
    blink: BlinkPhases,
}

/// The grid state a scene drew.
#[derive(Clone, Copy)]
struct Drawn {
    grid: u64,
    revision: u64,
    size: GridSize,
    /// Where the cursor was drawn, unless the grid hid it.
    cursor: Option<CellPosition>,
}

impl Drawn {
    fn of(grid: &TerminalGrid) -> Self {
        Self {
            grid: grid.identity(),
            revision: grid.revision(),
            size: grid.size(),
            cursor: visible_cursor(grid),
        }
    }
}

/// Scene numbering shared with the render world, which stores a scene's
/// generation in `acknowledged` once it has drawn it.
#[derive(Default)]
struct Submissions {
    generation: u64,
    acknowledged: Arc<AtomicU64>,
}

impl Submissions {
    /// Numbers the next scene.
    fn next(&mut self) -> (Arc<AtomicU64>, u64) {
        self.generation = self.generation.wrapping_add(1);
        (self.acknowledged.clone(), self.generation)
    }

    /// Whether the render world has drawn every submitted scene.
    fn all_drawn(&self) -> bool {
        self.acknowledged.load(Ordering::Acquire) == self.generation
    }

    /// Acknowledges every submitted scene, as drawing them would.
    #[cfg(test)]
    fn acknowledge(&self) {
        self.acknowledged.store(self.generation, Ordering::Release);
    }
}

impl BatchMainState {
    /// Withdraws the terminal's scenes that have not drawn (keeping the atlas
    /// entries they carried) and has the next sync measure and repaint
    /// everything.
    fn invalidate(&mut self, queue: &mut SceneQueue) {
        queue.discard(self.output.id(), &mut self.glyph_atlas);
        self.retained.drawn = None;
        self.measure.raster = None;
    }

    fn new(source: TypeId, output: Handle<Image>) -> Self {
        Self {
            source,
            output,
            fonts: FontUse::default(),
            last_failure: None,
            last_config: None,
            palette: Palette::default(),
            measure: FontMeasurement::default(),
            retained: Retained::default(),
            submissions: Submissions::default(),
            shapes: ShapeCaches::default(),
            glyph_atlas: UnifiedGlyphAtlas::default(),
            scratch: SceneScratch::default(),
            repaint_rows: Vec::new(),
            device: 0,
        }
    }

    /// The grid revision the last scene drew.
    #[cfg(test)]
    fn drawn_revision(&self) -> Option<u64> {
        self.retained.drawn.map(|drawn| drawn.revision)
    }

    /// The raster metrics in use.
    #[cfg(test)]
    fn raster(&self) -> RasterMetrics {
        self.measure.raster.expect("measured metrics")
    }

    /// The retained rows' ink reach and blinking.
    #[cfg(test)]
    fn rows(&self) -> &RowStates {
        &self.retained.rows
    }
}

#[derive(Clone, Copy)]
struct DrawBatch {
    texture: AssetId<Image>,
    start: u32,
    count: u32,
    blend: Blend,
}

/// How a draw batch writes its target.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Blend {
    /// Alpha-blend over the target.
    Alpha,
    /// Replace the destination. Used for cell backgrounds so a translucent
    /// theme background does not accumulate over stale texels when only some
    /// rows are repainted.
    Replace,
}

struct BatchScene {
    submission: Option<(Arc<AtomicU64>, u64)>,
    destination: AssetId<Image>,
    /// The terminal's atlas texture, and the entries to write to it first.
    atlas: AssetId<Image>,
    /// The atlas texture's width and height when this scene was built.
    atlas_size: u32,
    atlas_uploads: Vec<AtlasUpload>,
    /// Whether `atlas_uploads` holds every entry of the atlas.
    atlas_fresh: bool,
    destination_size: UVec2,
    instances: Vec<QuadInstance>,
    batches: Vec<DrawBatch>,
    /// The color a full scene first clears its target to; a partial or
    /// withdrawn one loads it.
    clear: Option<Color>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct BlinkPhases {
    slow_hidden: bool,
    rapid_hidden: bool,
    cursor_hidden: bool,
}

impl BlinkPhases {
    fn at(elapsed: f64, config: &TerminalRenderConfig) -> Self {
        Self {
            slow_hidden: super::blink_hidden(elapsed, config.blink.slow_hz),
            rapid_hidden: super::blink_hidden(elapsed, config.blink.rapid_hz),
            cursor_hidden: super::blink_hidden(elapsed, config.cursor.blink_hz),
        }
    }

    fn hides(self, style: &ResolvedStyle) -> bool {
        (self.rapid_hidden && style.any(StyleFlags::RAPID_BLINK))
            || (self.slow_hidden && style.any(StyleFlags::SLOW_BLINK))
    }
}

/// Scenes the main world has built and the render world has not taken yet,
/// at most one per terminal output, and what the render world must
/// withdraw or free. Nothing is scanned per frame: sync submits scenes,
/// suspension withdraws them, removal releases a terminal's resources and
/// extraction drains the queue.
#[derive(Resource, Default)]
struct SceneQueue {
    scenes: HashMap<AssetId<Image>, BatchScene>,
    /// Outputs whose extracted scenes must no longer draw.
    withdrawn: HashSet<AssetId<Image>>,
    /// Outputs and atlases of removed terminals.
    released: Vec<(AssetId<Image>, AssetId<Image>)>,
    /// Whether a render world takes scenes. Until one does, it holds no
    /// scene or atlas to withdraw or free.
    extracting: bool,
    /// Counts the render devices recreated (after a device loss), which
    /// start with blank terminal textures and no atlases. Shared with the
    /// render world.
    device: Arc<AtomicU64>,
}

/// Puts `scene` in place of its destination's undrawn scene, whose atlas
/// entries it carries.
fn supersede(scenes: &mut HashMap<AssetId<Image>, BatchScene>, mut scene: BatchScene) {
    if let Some(older) = scenes.remove(&scene.destination) {
        older.carry_into(&mut scene.atlas_uploads, &mut scene.atlas_fresh);
    }
    scenes.insert(scene.destination, scene);
}

impl SceneQueue {
    /// Drops `output`'s queued scene, handing the atlas entries it carried
    /// back to `atlas` for the next scene, and has the render world withdraw
    /// any scene of it that has not drawn.
    fn discard(&mut self, output: AssetId<Image>, atlas: &mut UnifiedGlyphAtlas) {
        if let Some(scene) = self.scenes.remove(&output) {
            scene.carry_into(&mut atlas.uploads, &mut atlas.fresh);
        }
        if self.extracting {
            self.withdrawn.insert(output);
        }
    }

    /// Drops a removed terminal's scene and has the render world free its
    /// scene and atlas.
    fn release(&mut self, output: AssetId<Image>, atlas: AssetId<Image>) {
        self.scenes.remove(&output);
        if self.extracting {
            self.released.push((output, atlas));
        }
    }

    #[cfg(test)]
    fn scene(&self, output: AssetId<Image>) -> Option<&BatchScene> {
        self.scenes.get(&output)
    }
}

/// The terminal's scene waiting for extraction.
#[cfg(test)]
fn queued(world: &World, entity: Entity) -> Option<&BatchScene> {
    let output = world.get::<BatchMainState>(entity)?.output.id();
    world.resource::<SceneQueue>().scene(output)
}

/// Takes the terminal's queued scene and acknowledges it, as extraction
/// and the GPU would.
#[cfg(test)]
fn take_queued(world: &mut World, entity: Entity) -> Option<BatchScene> {
    let output = world.get::<BatchMainState>(entity)?.output.id();
    let scene = world.resource_mut::<SceneQueue>().scenes.remove(&output)?;
    let state = world.get::<BatchMainState>(entity)?;
    state.submissions.acknowledge();
    Some(scene)
}

/// Scenes the render world has taken and not drawn yet, per output.
#[derive(Resource, Default)]
struct PendingBatchScenes {
    scenes: HashMap<AssetId<Image>, BatchScene>,
    /// Atlases of removed terminals, freed before the next draw.
    released_atlases: Vec<AssetId<Image>>,
}

impl BatchScene {
    /// Prepends the atlas entries of this superseded scene, which never
    /// drew, to the newer `uploads` (a newer scene's, or the atlas's own), so
    /// no entry the newer one relies on is lost.
    ///
    /// Fresh newer uploads already carry every entry, and the superseded ones
    /// predate the atlas's last clear, so they are dropped. This keeps queued
    /// uploads within one atlas's worth when nothing extracts scenes.
    fn carry_into(self, uploads: &mut Vec<AtlasUpload>, fresh: &mut bool) {
        if !*fresh {
            let mut older = self.atlas_uploads;
            older.append(uploads);
            *uploads = older;
            *fresh = self.atlas_fresh;
        }
    }

    /// Keeps the atlas entries of a scene that must not draw: nothing is
    /// drawn, cleared or acknowledged, and a later scene absorbs it.
    fn withdraw(&mut self) {
        self.instances.clear();
        self.batches.clear();
        self.clear = None;
        self.submission = None;
    }
}

/// Registration changes only when font assets change. Bevy assigns aliases
/// through `Assets<Font>` during registration, so change detection also covers
/// the update after an asset arrives but before its family is usable.
#[derive(Default, Resource)]
struct FontCatalog {
    registered: HashSet<AssetId<Font>>,
    /// Font assets with events this update.
    changed: Vec<AssetId<Font>>,
    /// Whether the registered set changed this update.
    registration_changed: bool,
    initialized: bool,
    #[cfg(test)]
    scans: usize,
}

impl FontCatalog {
    /// Rescans the registered fonts on the first update and after font
    /// assets change; says whether they changed.
    fn refresh(&mut self, fonts: &Res<Assets<Font>>, font_cx: &mut ResMut<FontCx>) -> bool {
        if self.initialized && !fonts.is_changed() {
            return false;
        }
        self.initialized = true;
        #[cfg(test)]
        {
            self.scans += 1;
        }
        let registered = fonts
            .iter()
            .filter(|(_, font)| {
                !font.alias.is_empty() && font_cx.collection.family_by_name(&font.alias).is_some()
            })
            .map(|(id, _)| id)
            .collect();
        let changed = self.registered != registered;
        self.registered = registered;
        changed
    }
}

/// Records this update's font asset events and registration changes, once
/// for every source's sync.
fn refresh_font_catalog(
    mut catalog: ResMut<FontCatalog>,
    events: Option<MessageReader<AssetEvent<Font>>>,
    fonts: Option<Res<Assets<Font>>>,
    font_cx: Option<ResMut<FontCx>>,
) {
    let catalog = &mut *catalog;
    // Retain event storage and rebuild registration only after asset changes.
    catalog.changed.clear();
    if let Some(mut events) = events {
        catalog
            .changed
            .extend(events.read().map(|event| match *event {
                AssetEvent::Added { id }
                | AssetEvent::Modified { id }
                | AssetEvent::Removed { id }
                | AssetEvent::Unused { id }
                | AssetEvent::LoadedWithDependencies { id } => id,
            }));
    }
    catalog.registration_changed = match (fonts, font_cx) {
        (Some(fonts), Some(mut font_cx)) => catalog.refresh(&fonts, &mut font_cx),
        _ => {
            catalog.initialized = false;
            false
        }
    };
}

/// The world state the sync reads besides the terminals: Bevy's text,
/// image, font, time and device resources, and the renderer's own.
#[derive(bevy::ecs::system::SystemParam)]
struct SyncResources<'w> {
    text: Option<TextResources<'w>>,
    time: Option<Res<'w, Time>>,
    asset_server: Option<Res<'w, AssetServer>>,
    device: Option<Res<'w, RenderDevice>>,
    catalog: Res<'w, FontCatalog>,
    queue: ResMut<'w, SceneQueue>,
}

fn sync_terminals<S: TerminalSource>(
    mut terminals: Query<TerminalQuery<S>>,
    mut resources: SyncResources,
) {
    if terminals.is_empty() {
        return;
    }
    if resources.text.is_none() {
        warn_once!(
            "bevy_terminal: Bevy's text resources are missing (add DefaultPlugins or \
             TextPlugin); terminals will not render"
        );
    }
    let expected = TypeId::of::<S>();
    for (entity, source, config, state, output, stats) in &mut terminals {
        if state.source == expected {
            let terminal = (entity, config, state, output, stats);
            sync_entity(terminal, source.grid(), source.is_changed(), &mut resources);
        }
    }
}

/// Brings one terminal drawing `grid` up to date, and writes its status
/// and statistics.
fn sync_entity(
    (entity, config, mut state, mut output, mut stats): TerminalParts<'_>,
    grid: &TerminalGrid,
    source_changed: bool,
    resources: &mut SyncResources<'_>,
) {
    let SyncResources {
        text,
        time,
        asset_server,
        device,
        catalog,
        queue,
    } = resources;
    let limit = texture_limit(device.as_deref());
    let generation = queue.device.load(Ordering::Acquire);
    let device_changed = state.device != generation;
    if device_changed {
        // A recreated render device starts with a blank texture and no
        // atlas: rebuild and repaint everything.
        state.device = generation;
        state.invalidate(queue);
    }
    // Inspect effective values only when the component was touched. Invalid
    // scale/blink inputs have documented fallbacks and must compare as such.
    // A change is recorded before anything below can fail, so none is missed.
    let config_touched = config.is_changed();
    let mut config_changed = false;
    if config_touched || state.last_config.is_none() {
        let mut effective = (*config).clone();
        effective.raster.scale = resolve_raster_scale(effective.raster.scale);
        for frequency in [
            &mut effective.blink.slow_hz,
            &mut effective.blink.rapid_hz,
            &mut effective.cursor.blink_hz,
        ] {
            *frequency = frequency.filter(|hz| hz.is_finite() && *hz > 0.0);
        }
        if state.last_config.as_ref() != Some(&effective) {
            config_changed = true;
            if state.last_config.as_ref().is_none_or(|previous| {
                previous.font != effective.font
                    || previous.sizing != effective.sizing
                    || previous.raster != effective.raster
            }) {
                state.measure = FontMeasurement::default();
                state.fonts = FontUse::of(&effective.font);
            }
            state.palette = Palette::new(&effective.theme);
            state.last_config = Some(effective);
        }
    }
    let mut next_stats = TerminalStats::default();
    let result = 'sync: {
        let Some(text) = text.as_mut() else {
            break 'sync Err(TerminalFailure::MissingTextResources.into());
        };
        if !config.sizing.is_valid() {
            break 'sync Err(TerminalFailure::InvalidSizing.into());
        }
        let config = &*config;
        // Handle fonts become usable only once Bevy registers them with the font
        // context (assigning an alias); glyphs shaped before that used a fallback
        // family and must be re-shaped afterwards.
        let fonts = &state.fonts;
        let fonts_ready = fonts.ids.iter().all(|id| catalog.registered.contains(id));
        let fonts_changed = fonts.ready != fonts_ready
            || fonts.ids.iter().any(|id| catalog.changed.contains(id))
            || (fonts.named
                && (catalog.registration_changed
                    || catalog
                        .changed
                        .iter()
                        .any(|id| catalog.registered.contains(id))));
        state.fonts.ready = fonts_ready;
        if fonts_changed {
            state.measure = FontMeasurement::default();
        }
        if !fonts_ready {
            let failed = state.fonts.ids.iter().any(|id| {
                let invalid = text
                    .fonts
                    .get(*id)
                    .is_some_and(|font| !font.alias.is_empty() && !catalog.registered.contains(id));
                invalid
                    || asset_server.as_ref().is_some_and(|server| {
                        matches!(
                            server.get_load_state(*id),
                            Some(bevy::asset::LoadState::Failed(_))
                        )
                    })
            });
            break 'sync Err(if failed {
                TerminalFailure::FontFailed.into()
            } else {
                SyncError::Loading
            });
        }
        // A terminal that failed to shape, fit, or reallocate stays idle until
        // one of the inputs that decided it changes.
        if matches!(
            output.status,
            TerminalStatus::Failed(
                TerminalFailure::ShapingFailed
                    | TerminalFailure::TextureTooLarge
                    | TerminalFailure::OutputUnavailable
            )
        ) && !(source_changed
            || config_touched
            || config_changed
            || fonts_changed
            || device_changed)
        {
            break 'sync Ok(None);
        }
        sync_terminal(
            grid,
            SyncInput {
                config,
                config_changed,
                elapsed: time.as_ref().map_or(0.0, |time| time.elapsed_secs_f64()),
                texture_limit: limit,
            },
            &mut state,
            &mut next_stats,
            text,
            queue,
        )
    };
    // The one place a terminal's statistics, status and cell are written. A
    // failed update submitted nothing: its shape misses happened, its rows
    // and quads were never drawn.
    if result.is_err() {
        next_stats.changed_rows = 0;
        next_stats.solid_quads = 0;
        next_stats.glyph_quads = 0;
    }
    stats.set_if_neq(next_stats);
    let status = match result {
        Ok(Some(geometry)) => {
            state.last_failure = None;
            TerminalStatus::Ready(geometry)
        }
        Ok(None) => return,
        Err(error) => {
            // Failed partial construction cannot publish provisional geometry.
            let status = match error {
                SyncError::Loading => TerminalStatus::Loading,
                SyncError::Failed(failure) => TerminalStatus::Failed(failure),
                SyncError::Shaping(failure) => {
                    if state.last_failure.as_ref() != Some(&failure) {
                        warn!(?entity, "bevy_terminal: {failure}");
                        state.last_failure = Some(failure);
                    }
                    TerminalStatus::Failed(TerminalFailure::ShapingFailed)
                }
            };
            // Metrics that are only too large stay valid: keeping them lets
            // an idle oversized terminal skip measuring.
            let measured = state
                .measure
                .raster
                .filter(|_| status == TerminalStatus::Failed(TerminalFailure::TextureTooLarge));
            state.invalidate(queue);
            state.measure.raster = measured;
            status
        }
    };
    // Written only on change, so `Changed<TerminalTexture>` observers are
    // not woken every frame.
    if output.status != status {
        if status == TerminalStatus::Failed(TerminalFailure::OutputUnavailable) {
            warn!(
                ?entity,
                "bevy_terminal: could not reallocate a terminal texture in place"
            );
        }
        output.status = status;
    }
    // The measured cell outlives a grid too large for it, so the grid can be
    // fitted to it, unless one cell alone is too large and no grid fits.
    let cell = state
        .measure
        .raster
        .filter(|raster| raster.cell_size.cmple(Vec2::splat(limit as f32)).all())
        .map(|raster| CellGeometry {
            physical_size: raster.cell_size,
            raster_scale: raster.scale,
            texture_limit: limit,
        });
    if output.cell != cell {
        output.cell = cell;
    }
}

/// Resolved inputs for one terminal in this update.
struct SyncInput<'a> {
    config: &'a TerminalRenderConfig,
    /// Whether the effective configuration changed, which repaints every row.
    config_changed: bool,
    /// Seconds since startup, for blink phases.
    elapsed: f64,
    texture_limit: u32,
}

/// Brings one terminal's scene up to date. Returns the geometry of a new
/// scene, whose image now has that size, or `None` when nothing needed
/// drawing. Nothing is published on failure, so partial construction never
/// leaks geometry.
fn sync_terminal(
    grid: &TerminalGrid,
    input: SyncInput<'_>,
    state: &mut BatchMainState,
    stats: &mut TerminalStats,
    text: &mut TextResources<'_>,
    queue: &mut SceneQueue,
) -> Result<Option<TerminalGeometry>, SyncError> {
    let SyncInput {
        config,
        config_changed,
        elapsed,
        texture_limit,
    } = input;
    let raster_scale = resolve_raster_scale(config.raster.scale);
    let BatchMainState {
        output,
        palette,
        measure,
        retained,
        submissions,
        shapes,
        glyph_atlas,
        scratch,
        repaint_rows: rows,
        ..
    } = state;
    // A font or a cell larger than a texture cannot be measured. A grid that
    // is too large can: its cell is measured first, to say which grid fits.
    // Each side is asked, as a side that is not a number fits nothing.
    let fits = |pixels: f32| pixels <= texture_limit as f32;
    let cell_fits = |cell: Vec2| fits(cell.x) && fits(cell.y);
    // Glyphs cached for other metrics go with them.
    let text_assets_changed = measure.raster.is_none();
    let raster = if let Some(raster) = measure.raster {
        raster
    } else {
        // An unmeasured cell is not geometry: no scene or measured geometry
        // is published until the selected face shapes.
        let advance = || match measure.advance {
            Some(advance) => Ok(advance),
            None => measure_advance(
                &config.font,
                &text.fonts,
                &mut text.text_pipeline,
                &mut text.font_cx,
                &mut text.layout_cx,
            )
            .map(|advance| *measure.advance.insert(advance))
            .map_err(|error| ShapingFailure::Advance {
                font: config.font.regular.clone(),
                error,
            }),
        };
        let (requested, line_height) = initial_raster(config.sizing, raster_scale, advance)?;
        // The font checked is the one probes rasterize.
        if !fits(requested.font_size) || !cell_fits(requested.cell_size) {
            return Err(TerminalFailure::TextureTooLarge.into());
        }
        let mut cx = text.context();
        let raster = refine_metrics(config, line_height, requested, &mut cx);
        if let Some(failure) = cx.failure {
            return Err(failure.into());
        }
        shapes.clear();
        glyph_atlas.clear();
        *measure.raster.insert(raster)
    };
    // Refining the cell to the font can grow it past the limit, and metrics
    // kept from an earlier update must fit the current one.
    let size = terminal_pixel_size(grid.size(), &raster);
    if size.max_element() > texture_limit || !cell_fits(raster.cell_size) || !fits(raster.font_size)
    {
        return Err(TerminalFailure::TextureTooLarge.into());
    }
    let blink = BlinkPhases::at(elapsed, config);
    // A phase flip only matters where it changes pixels: text phases when the
    // grid holds blinking cells, the cursor phase when the cursor shows.
    let text_blink_changed = (blink.slow_hidden != retained.blink.slow_hidden
        || blink.rapid_hidden != retained.blink.rapid_hidden)
        && retained.rows.blinking().next().is_some();
    let cursor_blink_changed = blink.cursor_hidden != retained.blink.cursor_hidden
        && retained.drawn.is_some_and(|drawn| drawn.cursor.is_some());
    let now = Drawn::of(grid);
    // Another configuration, glyph cache, grid or size repaints every row.
    let repaint = match retained.drawn {
        _ if config_changed || text_assets_changed => Repaint::Full,
        Some(drawn) if drawn.grid == now.grid && drawn.size == now.size => {
            if drawn.revision == now.revision && !text_blink_changed && !cursor_blink_changed {
                // Keep the recorded phases current so an irrelevant flip is
                // not mistaken for a change once blinking content appears.
                retained.blink = blink;
                return Ok(None);
            }
            rows.clear();
            rows.extend(grid.rows_changed_since(drawn.revision));
            // Only drawn cursors damage rows: a hidden one moves unseen.
            if drawn.cursor != now.cursor || cursor_blink_changed {
                rows.extend(drawn.cursor.into_iter().chain(now.cursor).map(|at| at.y));
            }
            if text_blink_changed {
                rows.extend(retained.rows.blinking());
            }
            rows.retain(|row| *row < now.size.height);
            rows.sort_unstable();
            rows.dedup();
            // Extraction can be delayed while a newly created output or glyph atlas reaches the
            // render world. If a newer payload is already waiting in the main world, make its
            // replacement a complete image of the newest grid so rows changed by an intermediate
            // payload cannot be lost when that payload is superseded.
            // An image that `publish` is about to replace needs a complete one too.
            let intact = submissions.all_drawn() && is_sized(&text.images, output.id(), size);
            let Some(repaint) = Repaint::for_rows(rows, now.size.height, intact) else {
                retained.drawn = Some(now);
                retained.blink = blink;
                return Ok(None);
            };
            repaint
        }
        _ => Repaint::Full,
    };

    #[cfg(feature = "timings")]
    let scene_start = Instant::now();
    let mut input = SceneInput {
        grid,
        config,
        palette,
        raster,
        repaint,
        destination: output.id(),
        blink,
    };
    let mut cx = text.context();
    let mut last = false;
    // Sprites the atlas had no room for may fit what a changed grid shows.
    let mut restart = glyph_atlas.lost_sprite
        && (retained.drawn)
            .is_none_or(|drawn| (drawn.grid, drawn.revision) != (now.grid, now.revision));
    let mut scene = loop {
        // The atlas filled up: start it afresh, larger while it can grow,
        // with only what this frame shows. Glyphs that do not fit the
        // largest atlas are drawn from Bevy's atlases.
        if restart {
            debug!("bevy_terminal: glyph atlas full; rebuilding it for the current frame");
            shapes.clear();
            last = !glyph_atlas.restart();
            input.repaint = Repaint::Full;
        }
        let scene = build_scene(
            input,
            &mut cx,
            shapes,
            glyph_atlas,
            scratch,
            &mut retained.rows,
            stats,
        );
        // A failed scene is not drawn, so it is not rebuilt either.
        restart = glyph_atlas.overflowed && !last;
        if !restart || cx.failure.is_some() {
            break scene;
        }
    };
    // An overflow is this update's alone: only a glyph that does not fit
    // later, or a sprite left blank, starts the atlas afresh again.
    glyph_atlas.overflowed = false;
    // A failed scene took its time too.
    #[cfg(feature = "timings")]
    {
        stats.scene_ns = scene_start.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
    }
    if let Some(failure) = cx.failure {
        return Err(failure.into());
    }
    let geometry = publish(
        &mut text.images,
        output.id(),
        TerminalGeometry {
            grid: now.size,
            size,
            raster_scale,
            physical_cell_size: raster.cell_size,
            physical_font_size: raster.font_size,
        },
    )?;
    stats.draw_batches = u32::try_from(scene.batches.len()).unwrap_or(u32::MAX);
    scene.submission = Some(submissions.next());
    supersede(&mut queue.scenes, scene);
    retained.drawn = Some(now);
    retained.blink = blink;
    Ok(Some(geometry))
}

/// Whether the `output` image exists at `size`.
fn is_sized(images: &Assets<Image>, output: AssetId<Image>, size: UVec2) -> bool {
    images.get(output).is_some_and(|image| image.size() == size)
}

/// Sizes `output` to `geometry`, the only way geometry is published, so an
/// image and the geometry describing it cannot disagree. The image is
/// reallocated in place so its handle stays stable; the render world
/// recreates the GPU texture.
fn publish(
    images: &mut Assets<Image>,
    output: AssetId<Image>,
    geometry: TerminalGeometry,
) -> Result<TerminalGeometry, SyncError> {
    if !is_sized(images, output, geometry.size)
        && images
            .insert(output, make_target_image(geometry.size))
            .is_err()
    {
        return Err(TerminalFailure::OutputUnavailable.into());
    }
    Ok(geometry)
}

#[cfg(test)]
mod invariants;
#[cfg(test)]
mod probe;
#[cfg(test)]
mod replay;
#[cfg(test)]
mod tests;
