//! Reading the pages of a PDF document.

use crate::content::{TypedIter, UntypedIter};
use crate::hash;
use crate::lost::{Lost, Memo};
use crate::object::Array;
use crate::object::Dict;
use crate::object::Name;
use crate::object::Rect;
use crate::object::Stream;
use crate::object::dict::keys::*;
use crate::object::stream::{DecodeFailure, StreamError};
use crate::object::{MaybeRef, Null, Object, ObjectIdentifier};
use crate::reader::ReaderContext;
use crate::sync::OnceLock;
use crate::transform::Transform;
use crate::util::FloatExt;

use crate::xref::{ContentKey, XRef};
use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use core::ops::Deref;

mod geometry;
mod inherit;
mod text;
mod tree;

pub use geometry::{GeometryError, VisibleGeometry};
pub use inherit::{Inheritable, Inheritance, InheritanceError};

/// The pages in listing order, including repeated leaves.
pub struct Pages<'a> {
    pages: Vec<Page<'a>>,
    xref: &'a XRef,
    lost: Lost,
    root: Option<tree::Key<'a>>,
}

impl<'a> Pages<'a> {
    pub(crate) fn new(ctx: &ReaderContext<'a>, xref: &'a XRef) -> Option<Self> {
        let (walked, walk_lost) = xref.apart(|| {
            let (id, root) = tree::root(xref)?;
            let kids = root.get_single::<Array<'_>>(KIDS);
            if kids.is_none() && root.get_single::<Name<'_>>(TYPE).as_deref() != Some(PAGE) {
                return None;
            }
            let (tree, pages) = tree::walk(xref, id, root);
            if xref.is_repaired()
                && kids.is_some_and(|a| a.raw_iter().next().is_some())
                && pages.is_empty()
            {
                return None;
            }
            Some((tree, pages))
        });
        let ((tree, listed), lost) = match walked {
            Some((tree, listed)) => ((tree, listed), walk_lost),
            _ => {
                if let Some(evidence) = xref.evidence() {
                    evidence.record(None, crate::evidence::ReadIssue::PageTree);
                }
                let (scanned, lost) = xref.apart(|| tree::scan(xref));
                let lost = lost.or(walk_lost);
                ((tree::Tree::default(), scanned), lost)
            }
        };
        let pages = Inherited::find(xref, &tree, &listed)
            .into_iter()
            .zip(listed)
            .map(|((inherited, unreadable), listed)| Page::new(listed, inherited, unreadable, ctx))
            .collect();
        Some(Self {
            pages,
            xref,
            lost,
            root: tree.root,
        })
    }

    /// The first unreadable listed object encountered while reading this item.
    pub fn unreadable(&self) -> Option<ObjectIdentifier> {
        self.lost
    }

    /// Return the xref table (of the document the pages belong to).
    pub fn xref(&self) -> &'a XRef {
        self.xref
    }
}

impl<'a> Deref for Pages<'a> {
    type Target = [Page<'a>];

    fn deref(&self) -> &Self::Target {
        &self.pages
    }
}

/// An error reading a page content stream or an element of its contents array.
#[derive(Debug, Copy, Clone)]
pub enum ContentError {
    /// The part is no stream, or its object cannot be parsed.
    Unreadable(Option<ObjectIdentifier>),
    /// The part's stream cannot be decrypted or decoded.
    Decode(Option<ObjectIdentifier>, DecodeFailure),
}

/// Ordered self-contained stream dictionaries and payloads, including array separator semantics.
#[derive(Eq)]
pub struct StoredContents<'a> {
    array: bool,
    unique: Vec<(&'a [u8], &'a [u8])>,
    order: Vec<usize>,
}

impl Ord for StoredContents<'_> {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        use core::cmp::Ordering::Equal;
        let bytes = |a: &[u8], b: &[u8]| {
            if core::ptr::eq(a, b) {
                Equal
            } else {
                a.len().cmp(&b.len()).then_with(|| a.cmp(b))
            }
        };
        self.array
            .cmp(&other.array)
            .then_with(|| self.unique.len().cmp(&other.unique.len()))
            .then_with(|| self.order.len().cmp(&other.order.len()))
            .then_with(|| self.order.cmp(&other.order))
            .then_with(|| {
                self.unique
                    .iter()
                    .zip(&other.unique)
                    .map(|((dict, data), (other_dict, other_data))| {
                        bytes(dict, other_dict).then_with(|| bytes(data, other_data))
                    })
                    .find(|&order| order != Equal)
                    .unwrap_or(Equal)
            })
    }
}

impl PartialOrd for StoredContents<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for StoredContents<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

/// A page dictionary with its effective resources, boxes and rotation.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub struct PageKey<'a> {
    dict: ContentKey<'a>,
    resources: [ContentKey<'a>; 7],
    boxes: [u64; 8],
    rotation: u8,
}

/// The rotation of the page.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Rotation {
    /// No rotation.
    None,
    /// A rotation of 90 degrees.
    Horizontal,
    /// A rotation of 180 degrees.
    Flipped,
    /// A rotation of 270 degrees.
    FlippedHorizontal,
}

struct Inherited<'a> {
    geometry: Result<VisibleGeometry, GeometryError>,
    media_box: Option<Rect>,
    crop_box: Option<Rect>,
    rotation: Rotation,
    resources: Resources<'a>,
}

impl<'a> Inherited<'a> {
    fn find(
        xref: &'a XRef,
        tree: &tree::Tree<'a>,
        listed: &[tree::Listed<'a>],
    ) -> Vec<(Self, Lost)> {
        let mut lookups = inherit::Lookups::new(xref, tree.root, Some(tree));
        let mut operands = geometry::Operands::new(xref);
        let mut resources = Memo::<ContentKey<'a>, Resources<'a>>::default();
        let mut read_resources = |found: Option<Object<'a>>| match found {
            Some(Object::Dict(dict)) => resources
                .get(xref, dict.content_key(), || {
                    Resources::read(|key| tree::value(xref, &dict, key))
                })
                .clone(),
            _ => Resources::new(Dict::empty()),
        };
        let mut refresh = 0;
        let mut inherited: Vec<_> = listed
            .iter()
            .enumerate()
            .map(|(index, page)| {
                let start = page.start();
                let repaired = lookups.repaired();
                let mut resolve = |lookups: &mut inherit::Lookups<'_, 'a>| {
                    xref.apart(|| {
                        let found = lookups.get(&start, Inheritable::Resources);
                        let ((media_box, crop_box, rotation, geometry), lost) = xref.watch(|| {
                            let unit = operands.unit(&page.dict);
                            let mut rect =
                                |key| lookups.get(&start, key).map(|value| operands.rect(value));
                            let media = rect(Inheritable::MediaBox);
                            let crop = rect(Inheritable::CropBox);
                            let rotate = lookups.get(&start, Inheritable::Rotate);
                            let failed = media.is_err() || crop.is_err() || rotate.is_err();
                            let (media, valid_media) = media.unwrap_or_default();
                            let (crop, valid_crop) = crop.unwrap_or_default();
                            let rotate = rotate.ok().flatten();
                            let rotation = rotation(rotate.clone());
                            let geometry = if failed {
                                Err(GeometryError::ParentLoop)
                            } else {
                                geometry::visible_geometry(media, crop, rotate, unit)
                            };
                            (
                                media.filter(|_| valid_media),
                                crop.filter(|_| valid_crop),
                                rotation,
                                geometry,
                            )
                        });
                        let geometry = if found.is_err() {
                            Err(GeometryError::ParentLoop)
                        } else {
                            geometry.map(|g| VisibleGeometry { lost, ..g })
                        };
                        let resources = read_resources(found.ok().flatten());
                        Self {
                            media_box,
                            crop_box,
                            geometry,
                            rotation,
                            resources,
                        }
                    })
                };
                let result = resolve(&mut lookups);
                if !repaired && lookups.repaired() {
                    refresh = index;
                    resolve(&mut lookups)
                } else {
                    result
                }
            })
            .collect();
        for (page, (item, _)) in listed.iter().zip(&mut inherited).take(refresh) {
            (item.resources, _) = xref.apart(|| {
                read_resources(
                    lookups
                        .get(&page.start(), Inheritable::Resources)
                        .ok()
                        .flatten(),
                )
            });
        }
        inherited
    }
}

impl<'a> tree::Listed<'a> {
    fn start(&self) -> inherit::Start<'a, '_> {
        inherit::Start {
            key: tree::Key::of(self.id, &self.dict),
            dict: &self.dict,
            under: self.under,
        }
    }
}

fn rotation(value: Option<Object<'_>>) -> Rotation {
    let Some(Object::Number(number)) = value else {
        return Rotation::None;
    };
    let Ok(degrees) = i32::try_from(number.as_i64()) else {
        return Rotation::None;
    };
    match degrees.rem_euclid(360) {
        90 => Rotation::Horizontal,
        180 => Rotation::Flipped,
        270 => Rotation::FlippedHorizontal,
        _ => Rotation::None,
    }
}

/// A PDF page.
pub struct Page<'a> {
    geometry: Result<VisibleGeometry, GeometryError>,
    id: Option<ObjectIdentifier>,
    inner: Dict<'a>,
    media_box: Rect,
    crop_box: Rect,
    rotation: Rotation,
    page_streams: OnceLock<(Option<Box<[u8]>>, Lost)>,
    checked_operations: OnceLock<Result<Box<[u8]>, crate::evidence::ReadEvidence>>,
    resources: Resources<'a>,
    unreadable: Lost,
    ctx: ReaderContext<'a>,
    under: Option<u32>,
}

impl<'a> Page<'a> {
    fn new(
        listed: tree::Listed<'a>,
        inherited: Inherited<'a>,
        unreadable: Lost,
        reader_ctx: &ReaderContext<'a>,
    ) -> Self {
        let media_box = inherited.media_box.unwrap_or(A4);
        let crop_box = inherited.crop_box.unwrap_or(media_box);

        Self {
            geometry: inherited.geometry,
            id: listed.id,
            inner: listed.dict,
            media_box,
            crop_box,
            rotation: inherited.rotation,
            page_streams: OnceLock::new(),
            checked_operations: OnceLock::new(),
            resources: inherited.resources,
            unreadable,
            ctx: reader_ctx.clone(),
            under: listed.under,
        }
    }

    /// Identify pages with the same dictionary and inherited drawing parameters.
    pub fn key(&self) -> PageKey<'a> {
        let r = &self.resources;
        let corners = |rect: Rect| [rect.x0, rect.y0, rect.x1, rect.y1].map(f64::to_bits);
        let [m0, m1, m2, m3] = corners(self.media_box);
        let [c0, c1, c2, c3] = corners(self.crop_box);
        PageKey {
            dict: self.inner.content_key(),
            resources: [
                &r.ext_g_states,
                &r.fonts,
                &r.properties,
                &r.color_spaces,
                &r.x_objects,
                &r.patterns,
                &r.shadings,
            ]
            .map(Dict::content_key),
            boxes: [m0, m1, m2, m3, c0, c1, c2, c3],
            rotation: self.rotation as u8,
        }
    }

    /// The page object's identifier; `None` for a page written directly into a /Kids
    /// array. A /Kids entry that is not a dictionary is a page with no entries.
    pub fn obj_id(&self) -> Option<ObjectIdentifier> {
        self.id
    }

    fn checked_content(&self) -> Result<&[u8], crate::evidence::ReadEvidence> {
        use crate::evidence::{ReadEvidence, ReadIssue};
        self.checked_operations
            .get_or_init(|| {
                let mut bytes = Vec::new();
                self.read_contents(
                    &mut |chunk| {
                        bytes.extend_from_slice(chunk);
                        Ok(())
                    },
                    true,
                )
                .map_err(StreamError::into_source)
                .map_err(|error| {
                    let (id, kind) = match error {
                        ContentError::Unreadable(id) => (id, ReadIssue::PageContent),
                        ContentError::Decode(id, DecodeFailure::Budget) => {
                            (id, ReadIssue::MemoryBudget)
                        }
                        ContentError::Decode(id, _) => (id, ReadIssue::PageContent),
                    };
                    ReadEvidence {
                        object: id.or(self.id),
                        kind,
                    }
                })?;
                crate::content::validate_operations(&bytes).map_err(|offset| ReadEvidence {
                    object: self.id,
                    kind: ReadIssue::Operation(offset),
                })?;
                Ok(bytes.into_boxed_slice())
            })
            .as_deref()
            .map_err(|event| {
                if let Some(evidence) = self.xref().evidence() {
                    evidence.record(event.object, event.kind);
                }
                *event
            })
    }

    /// Return the cached decoded content of the page.
    pub fn page_stream(&self) -> Option<&[u8]> {
        if self.xref().evidence().is_some() {
            return self.checked_content().ok();
        }
        let (data, lost) = self.page_streams.get_or_init(|| {
            self.xref()
                .watch(|| self.read_page_stream().map(Vec::into_boxed_slice))
        });
        self.xref().note(*lost);
        data.as_deref()
    }

    /// Decode and concatenate the readable content streams.
    pub fn read_page_stream(&self) -> Option<Vec<u8>> {
        if self.xref().evidence().is_some() {
            return self.checked_content().ok().map(<[u8]>::to_vec);
        }
        if let Some(stream) = self.inner.get::<Stream<'_>>(CONTENTS) {
            Some(stream.decoded_page_content().ok()?.into_owned())
        } else if let Some(array) = self.inner.get::<Array<'_>>(CONTENTS) {
            let mut ranges = hash::Map::<_, core::ops::Range<usize>>::default();
            let mut collected = vec![];
            // A part that is no stream is passed over, as `MuPDF` passes it
            // over (`PyMuPDF` 1.28.2, observed): a null, a number, a dictionary,
            // a reference to none.
            for item in array.raw_iter() {
                let key = self.body_key(&item);
                if let Some(range) = key.and_then(|k| ranges.get(&k)) {
                    collected.extend_from_within(range.clone());
                    continue;
                }
                let stream = match item {
                    MaybeRef::Ref(r) => self.xref().get_with::<Stream<'_>>(r.into(), array.ctx()),
                    MaybeRef::NotRef(object) => object.into_stream(),
                };
                let Some(stream) = stream else {
                    continue;
                };
                let start = collected.len();
                if let Ok(data) = stream.decoded_page_content() {
                    collected.reserve(data.len() + 1);
                    collected.extend_from_slice(&data);
                    // Streams must have at least one whitespace in-between.
                    collected.push(b' ');
                }
                if let Some(key) = key {
                    ranges.insert(key, start..collected.len());
                }
            }

            Some(collected)
        } else {
            None
        }
    }

    /// Return the concatenated decoded content or the first content error.
    pub fn try_page_stream(&self) -> Result<Vec<u8>, ContentError> {
        let mut content = vec![];
        self.try_page_stream_to(&mut |data| content.extend_from_slice(data))?;
        Ok(content)
    }

    /// Identifies content whose strict decoding depends only on these stored bytes.
    pub fn stored_contents(&self) -> Option<StoredContents<'a>> {
        let xref = self.xref();
        let (key, lost) = xref.apart(|| {
            let contents = self
                .inner
                .get_raw::<Object<'_>>(CONTENTS)?
                .resolve(&self.ctx)?;
            match contents {
                Object::Array(array) => {
                    let mut resolved = hash::Map::default();
                    let mut unique = Vec::new();
                    let order = array
                        .raw_iter()
                        .map(|item| {
                            let key = self.body_key(&item);
                            let read = || {
                                let index = unique.len();
                                unique.push(
                                    item.resolve(&self.ctx)?.into_stream()?.stored_content()?,
                                );
                                Some(index)
                            };
                            match key {
                                Some(key) => *resolved.entry(key).or_insert_with(read),
                                None => read(),
                            }
                        })
                        .collect::<Option<_>>()?;
                    Some(StoredContents {
                        array: true,
                        unique,
                        order,
                    })
                }
                Object::Stream(stream) => Some(StoredContents {
                    array: false,
                    unique: vec![stream.stored_content()?],
                    order: Vec::new(),
                }),
                _ => None,
            }
        });
        if lost.is_some() { None } else { key }
    }

    /// Emits each decoded content stream and the separators between array entries.
    pub fn try_page_stream_to(&self, out: &mut dyn FnMut(&[u8])) -> Result<(), ContentError> {
        self.try_page_stream_with(&mut |bytes| {
            out(bytes);
            Ok(())
        })
        .map_err(StreamError::into_source)
    }

    /// Emits decoded contents until reading or writing a chunk fails.
    pub fn try_page_stream_with<E>(
        &self,
        out: &mut dyn FnMut(&[u8]) -> Result<(), E>,
    ) -> Result<(), StreamError<ContentError, E>> {
        self.read_contents(out, self.xref().evidence().is_some())
    }

    fn read_contents<E>(
        &self,
        out: &mut dyn FnMut(&[u8]) -> Result<(), E>,
        strict_parts: bool,
    ) -> Result<(), StreamError<ContentError, E>> {
        let xref = self.xref();
        let (result, lost) = xref.watch(|| {
            let resolve = |item: MaybeRef<Object<'a>>| {
                let id = item.as_obj_ref().map(Into::into);
                let value = item.resolve(&self.ctx);
                if strict_parts && value.is_none() {
                    return Err(ContentError::Unreadable(id));
                }
                Ok((id, value.unwrap_or(Object::Null(Null))))
            };
            let Some(contents) = self.inner.get_raw(CONTENTS) else {
                return if self.inner.contains_key(CONTENTS) {
                    Err(ContentError::Unreadable(self.id).into())
                } else {
                    Ok(())
                };
            };
            let (id, value) = resolve(contents)?;
            let Object::Array(array) = value else {
                return match value {
                    Object::Stream(stream) => stream
                        .drain_strict_with(out)
                        .map_err(|e| e.map_source(|e| ContentError::Decode(id, e))),
                    Object::Null(_) => Ok(()),
                    _ => Err(ContentError::Unreadable(id).into()),
                };
            };
            const REPEATED_STREAM_MAX: usize = 64 << 10;
            const REPEATED_CACHE_BUDGET: usize = 1 << 20;
            let items: Vec<_> = array.raw_iter().collect();
            // Count candidate aliases without resolving later objects before the sink accepts output.
            let location = |item: &MaybeRef<Object<'a>>| xref.entry_key(item.as_obj_ref()?.into());
            let mut counts = hash::Map::<_, usize>::default();
            for key in items.iter().filter_map(location) {
                *counts.entry(key).or_default() += 1;
            }
            let mut kept = hash::Map::<ContentKey<'a>, Vec<u8>>::default();
            let mut kept_bytes = 0_usize;
            for item in items {
                let repeat = location(&item)
                    .filter(|k| counts[k] > 1)
                    .and_then(|_| self.body_key(&item));
                if let Some(cached) = repeat.and_then(|key| kept.get(&key)) {
                    out(cached).map_err(StreamError::Sink)?;
                } else {
                    let (id, value) = resolve(item)?;
                    let stream = match value {
                        Object::Stream(stream) => stream,
                        Object::Null(_) if !strict_parts => continue,
                        _ => return Err(ContentError::Unreadable(id).into()),
                    };
                    let mut capture = repeat.map(|key| (key, Vec::new()));
                    stream
                        .drain_strict_with(&mut |chunk| {
                            out(chunk)?;
                            if let Some((_, buf)) = &mut capture {
                                let next = buf.len().saturating_add(chunk.len());
                                if next <= REPEATED_STREAM_MAX
                                    && kept_bytes.saturating_add(next) <= REPEATED_CACHE_BUDGET
                                {
                                    buf.extend_from_slice(chunk);
                                } else {
                                    capture = None;
                                }
                            }
                            Ok(())
                        })
                        .map_err(|e| e.map_source(|e| ContentError::Decode(id, e)))?;
                    if let Some((key, buf)) = capture {
                        kept_bytes += buf.len();
                        kept.insert(key, buf);
                    }
                }
                out(b" ").map_err(StreamError::Sink)?;
            }
            Ok(())
        });
        match (result, lost) {
            (Err(StreamError::Sink(e)), _) => Err(StreamError::Sink(e)),
            (_, Some(id)) => Err(ContentError::Unreadable(Some(id)).into()),
            (result, None) => result,
        }
    }

    fn body_key<T>(&self, item: &MaybeRef<T>) -> Option<ContentKey<'a>> {
        match item {
            MaybeRef::Ref(r) => self.ctx.xref().content_key((*r).into()),
            MaybeRef::NotRef(_) => None,
        }
    }

    /// The first unreadable listed object encountered while reading this item.
    pub fn unreadable(&self) -> Option<ObjectIdentifier> {
        self.unreadable
    }

    /// Get the resources of the page.
    pub fn resources(&self) -> &Resources<'a> {
        &self.resources
    }

    /// Checked visible geometry before the default paper size is substituted.
    pub fn visible_geometry(&self) -> Result<VisibleGeometry, GeometryError> {
        self.geometry
    }

    /// Get the media box of the page.
    pub fn media_box(&self) -> Rect {
        self.media_box
    }

    /// Get the rotation of the page.
    pub fn rotation(&self) -> Rotation {
        self.rotation
    }

    /// Get the crop box of the page.
    pub fn crop_box(&self) -> Rect {
        self.crop_box
    }

    /// Return the intersection of crop box and media box.
    pub fn intersected_crop_box(&self) -> Rect {
        self.crop_box().intersect(self.media_box())
    }

    /// Return the dimensions of the intersected crop box, or A4 for zero-area pages.
    pub fn base_dimensions(&self) -> (f32, f32) {
        let crop_box = self.intersected_crop_box();

        if (crop_box.width() as f32).is_nearly_zero() || (crop_box.height() as f32).is_nearly_zero()
        {
            (A4.width() as f32, A4.height() as f32)
        } else {
            (
                crop_box.width().max(1.0) as f32,
                crop_box.height().max(1.0) as f32,
            )
        }
    }

    /// Return the rotated width and height of the page.
    pub fn render_dimensions(&self) -> (f32, f32) {
        let (mut base_width, mut base_height) = self.base_dimensions();

        if matches!(
            self.rotation(),
            Rotation::Horizontal | Rotation::FlippedHorizontal
        ) {
            core::mem::swap(&mut base_width, &mut base_height);
        }

        (base_width, base_height)
    }

    /// Return an untyped iterator over the operators of the page's content stream.
    pub fn operations(&self) -> Result<UntypedIter<'_>, crate::evidence::ReadEvidence> {
        self.checked_content().map(UntypedIter::new)
    }

    /// Get the raw dictionary of the page.
    pub fn raw(&self) -> &Dict<'a> {
        &self.inner
    }

    /// Get the xref table (of the document the page belongs to).
    pub fn xref(&self) -> &'a XRef {
        self.ctx.xref()
    }

    /// Return a typed iterator over the operators of the page's content stream.
    pub fn typed_operations(&self) -> TypedIter<'_> {
        TypedIter::new(self.page_stream().unwrap_or_default())
    }

    /// Return the initial transform for rendering the page.
    pub fn initial_transform(&self, invert_y: bool) -> Transform {
        let crop_box = self.intersected_crop_box();
        let (_, base_height) = self.base_dimensions();
        let (width, height) = self.render_dimensions();

        let horizontal_t = Transform::ROTATE_CW_90 * Transform::translate((0.0, -width as f64));
        let flipped_horizontal_t =
            Transform::translate((0.0, height as f64)) * Transform::ROTATE_CCW_90;

        let rotation_transform = match self.rotation() {
            Rotation::None => Transform::IDENTITY,
            Rotation::Horizontal => {
                if invert_y {
                    horizontal_t
                } else {
                    flipped_horizontal_t
                }
            }
            Rotation::Flipped => {
                Transform::scale(-1.0) * Transform::translate((-width as f64, -height as f64))
            }
            Rotation::FlippedHorizontal => {
                if invert_y {
                    flipped_horizontal_t
                } else {
                    horizontal_t
                }
            }
        };

        let inversion_transform = if invert_y {
            Transform::new([1.0, 0.0, 0.0, -1.0, 0.0, base_height as f64])
        } else {
            Transform::IDENTITY
        };

        rotation_transform
            * inversion_transform
            * Transform::translate((-crop_box.x0, -crop_box.y0))
    }
}

/// A structure keeping track of the resources of a page.
#[derive(Clone, Debug)]
pub struct Resources<'a> {
    /// The raw dictionary of external graphics states.
    pub ext_g_states: Dict<'a>,
    /// The raw dictionary of fonts.
    pub fonts: Dict<'a>,
    /// The raw dictionary of properties.
    pub properties: Dict<'a>,
    /// The raw dictionary of color spaces.
    pub color_spaces: Dict<'a>,
    /// The raw dictionary of x objects.
    pub x_objects: Dict<'a>,
    /// The raw dictionary of patterns.
    pub patterns: Dict<'a>,
    /// The raw dictionary of shadings.
    pub shadings: Dict<'a>,
}

impl<'a> Resources<'a> {
    /// Create a new `Resources` object.
    pub fn new(resources: Dict<'a>) -> Self {
        Self::read(|key| resources.get::<Dict<'_>>(key))
    }

    fn read(mut category: impl FnMut(&'static [u8]) -> Option<Dict<'a>>) -> Self {
        let mut category = |key| category(key).unwrap_or_default();
        Self {
            ext_g_states: category(EXT_G_STATE),
            fonts: category(FONT),
            color_spaces: category(COLORSPACE),
            x_objects: category(XOBJECT),
            patterns: category(PATTERN),
            shadings: category(SHADING),
            properties: category(PROPERTIES),
        }
    }

    /// Get an external graphics state by name.
    pub fn get_ext_g_state(&self, name: &Name<'_>) -> Option<Dict<'a>> {
        self.ext_g_states.get(name)
    }

    /// Get a color space by name.
    pub fn get_color_space(&self, name: &Name<'_>) -> Option<Object<'a>> {
        self.color_spaces.get(name)
    }

    /// Get a font by name.
    pub fn get_font(&self, name: &Name<'_>) -> Option<Dict<'a>> {
        self.fonts.get(name)
    }

    /// Get a pattern by name.
    pub fn get_pattern(&self, name: &Name<'_>) -> Option<Object<'a>> {
        self.patterns.get(name)
    }

    /// Get an x object by name.
    pub fn get_x_object(&self, name: &Name<'_>) -> Option<Stream<'a>> {
        self.x_objects.get(name)
    }

    /// Get a shading by name.
    pub fn get_shading(&self, name: &Name<'_>) -> Option<Object<'a>> {
        self.shadings.get(name)
    }
}

const POINTS_PER_INCH: f64 = 72.0;
const POINTS_PER_MM: f64 = 1.0 / (10.0 * 2.54) * POINTS_PER_INCH;

/// The dimension of an A4 page.
pub const A4: Rect = Rect {
    x0: 0.0,
    y0: 0.0,
    x1: 210.0 * POINTS_PER_MM,
    y1: 297.0 * POINTS_PER_MM,
};

pub(crate) mod cached {
    use crate::page::Pages;
    use crate::reader::ReaderContext;
    use crate::xref::XRef;
    use core::ops::Deref;

    use crate::sync::Arc;

    pub(crate) struct CachedPages {
        pages: Pages<'static>,
        // Must come after `pages`, which borrows from it.
        _xref: Arc<XRef>,
    }

    impl CachedPages {
        pub(crate) fn new(xref: Arc<XRef>) -> Option<Self> {
            // SAFETY:
            // - The XRef's location is stable in memory:
            //   - We wrapped it in a `Arc` (or `Rc` in `no_std`), which implements `StableDeref`.
            //   - The struct owns the `Arc`, ensuring that the inner value is not dropped during the whole
            //     duration.
            // - The internal 'static lifetime is not leaked because its rewritten
            //   to the self-lifetime in `pages()`.
            let xref_reference: &'static XRef = unsafe { core::mem::transmute(xref.deref()) };

            let ctx = ReaderContext::new(xref_reference, false);
            let pages = Pages::new(&ctx, xref_reference)?;

            Some(Self { pages, _xref: xref })
        }

        pub(crate) fn get(&self) -> &Pages<'_> {
            &self.pages
        }
    }
}
