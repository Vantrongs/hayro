/*!
A crate for converting PDF pages into either `XObjects` or a new page via [`pdf-writer`](https://docs.rs/pdf-writer/).

This is an internal crate and not meant for external use. Therefore, it's not very
well-documented.
*/

#![forbid(unsafe_code)]
#![deny(missing_docs)]

mod primitive;

use flate2::Compression;
use flate2::write::ZlibEncoder;
use hayro_syntax::hash;
use hayro_syntax::object::dict::keys::{
    BBOX, COLORSPACE, EXT_G_STATE, FONT, GROUP, MATRIX, OC, OCPROPERTIES, PATTERN, PROPERTIES,
    RESOURCES, SHADING, SUBTYPE, TYPE, XOBJECT,
};
use hayro_syntax::object::stream::DecodeFailure;
use hayro_syntax::object::{Dict, ObjRef, Object, Stream, Written};
use hayro_syntax::page::{ContentError, Page, PageKey, Resources, Rotation};

use hayro_syntax::xref::ContentKey;
use pdf_writer::{Chunk, Content, Filter, Finish, Name, Rect, Ref};
use std::io;
use std::ops::Deref;
use std::ops::DerefMut;
use std::rc::Rc;

pub use hayro_syntax;
use hayro_syntax::Pdf;
pub use pdf_writer;
pub use pdf_writer::Settings as ChunkSettings;

/// Copy the queried objects and their dependencies into a shared chunk.
pub fn extract<'a>(
    pdf: &Pdf,
    new_ref: Box<dyn FnMut() -> Ref + 'a>,
    chunk_settings: ChunkSettings,
    queries: &[ExtractionQuery],
) -> Result<ExtractionResult, ExtractionError> {
    let mut chunk = Chunk::with_settings(chunk_settings);
    let result = extract_to(pdf, new_ref, chunk_settings, queries, &mut |part| {
        chunk.extend(&part);
        Ok(())
    })
    .map_err(|e| match e {
        ExtractToError::Source(e) => e,
        ExtractToError::Sink(_) => unreachable!("extending a chunk is infallible"),
    })?;
    Ok(ExtractionResult {
        chunk,
        root_refs: result.root_refs,
        page_tree_parent_ref: result.page_tree_parent_ref,
        oc_properties: result.oc_properties,
    })
}

/// A source or sink error that prevents completing extraction.
#[derive(Debug)]
pub enum ExtractToError {
    /// A required source object could not be copied.
    Source(ExtractionError),
    /// Writing to the destination failed.
    Sink(io::Error),
}

impl From<ExtractionError> for ExtractToError {
    fn from(error: ExtractionError) -> Self {
        Self::Source(error)
    }
}

impl From<io::Error> for ExtractToError {
    fn from(error: io::Error) -> Self {
        Self::Sink(error)
    }
}

/// Submit each completed chunk to the sink and return the references needed by its caller.
pub fn extract_to(
    pdf: &Pdf,
    new_ref: Box<dyn FnMut() -> Ref + '_>,
    chunk_settings: ChunkSettings,
    queries: &[ExtractionQuery],
    sink: &mut dyn FnMut(Chunk) -> io::Result<()>,
) -> Result<ExtractionResult<()>, ExtractToError> {
    extract_into(
        pdf,
        new_ref,
        chunk_settings,
        queries,
        Sink::<io::Sink>::Chunks(sink),
    )
}

/// Extracts pages and copies indirect stream bodies directly to a streaming PDF.
pub fn extract_streaming(
    pdf: &Pdf,
    new_ref: Box<dyn FnMut() -> Ref + '_>,
    chunk_settings: ChunkSettings,
    queries: &[ExtractionQuery],
    sink: &mut pdf_writer::StreamingPdf<impl io::Write>,
) -> Result<ExtractionResult<()>, ExtractToError> {
    extract_into(pdf, new_ref, chunk_settings, queries, Sink::Streaming(sink))
}

enum Sink<'a, W> {
    Chunks(&'a mut dyn FnMut(Chunk) -> io::Result<()>),
    Streaming(&'a mut pdf_writer::StreamingPdf<W>),
}

type FormEntries<'r, 'a> = (FormPlacement, Option<&'r Resources<'a>>);

impl<W: io::Write> Sink<'_, W> {
    fn chunk(&mut self, chunk: Chunk) -> io::Result<()> {
        match self {
            Self::Chunks(sink) => sink(chunk),
            Self::Streaming(pdf) => pdf.write_chunk(&chunk),
        }
    }

    fn copy_stream<'a>(
        &mut self,
        ctx: &mut ExtractionContext<'a>,
        id: Ref,
        source: ObjRef,
        stream: &Stream<'_>,
        form: Option<FormEntries<'_, 'a>>,
    ) -> Result<(), ExtractToError> {
        match self {
            Self::Chunks(_) => ctx.read_page(|ctx| {
                let bytes = stream
                    .try_raw_data()
                    .map_err(|e| ExtractionError::StreamData(source, e))?;
                let mut chunk = Chunk::with_settings(ctx.chunk_settings);
                let mut obj = chunk.stream(id, &bytes);
                let Ok(()) = copied_entries(stream, &mut *obj, form, ctx);
                obj.finish();
                ctx.completed.push(chunk);
                Ok::<_, ExtractionError>(())
            })?,
            Self::Streaming(output) => {
                let mut reader = ctx
                    .read_page(|_| stream.decrypted_reader())
                    .map_err(|e| ExtractionError::StreamData(source, e))?;
                output.write_stream(
                    id,
                    pdf_writer::StreamLength::Known(reader.remaining()),
                    |dict| ctx.read_page(|ctx| copied_entries(stream, dict, form, ctx)),
                    |out| {
                        let mut block = [0; primitive::BLOCK];
                        while reader.remaining() != 0 {
                            out.write_all(reader.read_block(&mut block))?;
                        }
                        Ok(())
                    },
                )?;
            }
        }
        ctx.flush(self)?;
        Ok(())
    }
}

fn copied_entries<'a, D: primitive::Entries>(
    stream: &Stream<'_>,
    dict: &mut D,
    form: Option<FormEntries<'_, 'a>>,
    ctx: &mut ExtractionContext<'a>,
) -> Result<(), D::Error> {
    let Some((placement, inherited)) = form else {
        return primitive::stream_entries(stream, dict, ctx, &[]);
    };
    dict.entry(Name(TYPE))?.primitive(Name(XOBJECT));
    dict.entry(Name(SUBTYPE))?.primitive(Name(b"Form"));
    let skip: &[&[u8]] = if inherited.is_some() {
        &[TYPE, SUBTYPE, BBOX, MATRIX, OC, RESOURCES]
    } else {
        &[TYPE, SUBTYPE, BBOX, MATRIX, OC]
    };
    primitive::stream_entries(stream, dict, ctx, skip)?;
    let [x0, y0, x1, y1] = placement.bbox;
    dict.entry(Name(BBOX))?.primitive(Rect::new(x0, y0, x1, y1));
    dict.entry(Name(MATRIX))?.array().items(placement.matrix);
    if let Some(resources) = inherited {
        resource_entries(resources, ctx, dict.entry(Name(RESOURCES))?.dict());
    }
    Ok(())
}

fn extract_into<W: io::Write>(
    pdf: &Pdf,
    new_ref: Box<dyn FnMut() -> Ref + '_>,
    chunk_settings: ChunkSettings,
    queries: &[ExtractionQuery],
    mut sink: Sink<'_, W>,
) -> Result<ExtractionResult<()>, ExtractToError> {
    let pages = pdf.pages();
    if let Some(id) = pages.unreadable() {
        return Err(ExtractionError::UnreadablePageTree(id.into()).into());
    }
    let xref = pdf.xref();
    let mut ctx = ExtractionContext::new(new_ref, pdf, chunk_settings, queries.len() > 1);

    let mut oc_properties = None;
    for query in queries {
        let page = || {
            pages
                .get(query.page_index)
                .ok_or(ExtractionError::InvalidPageIndex(query.page_index))
        };

        ctx.page = query.page_index;
        let mut pending_form = None;
        let (mut res, lost) = ctx.watch(&mut sink, |ctx| match query.query_type {
            ExtractionQueryType::XObject => write_xobject(page()?, query.page_index, None, ctx),
            ExtractionQueryType::UserSpaceXObject(bbox) => {
                write_xobject(page()?, query.page_index, Some(bbox), ctx)
            }
            ExtractionQueryType::Page => {
                let root_ref = ctx.new_ref();
                write_page(page()?, root_ref, query.page_index, ctx).map(|_| root_ref)
            }
            ExtractionQueryType::Form(obj, placement) => {
                prepare_form(obj, placement, page()?, ctx, &mut pending_form)
            }
            ExtractionQueryType::CatalogEntry(key) => {
                let reference = write_catalog_entry(key, ctx);
                if key == OCPROPERTIES && xref.has_optional_content_groups() {
                    oc_properties = Some(reference);
                }
                Ok(reference)
            }
        })?;
        if let Some(id) = lost {
            ctx.fail(match res {
                Err(error) => error,
                Ok(_) => ExtractionError::UnreadablePage(query.page_index, id.into()),
            });
        }

        if let Some(form) = pending_form {
            let resources = form
                .inherit_resources
                .then(|| pages[query.page_index].resources());
            match sink.copy_stream(
                &mut ctx,
                form.id,
                form.source,
                &form.stream,
                Some((form.placement, resources)),
            ) {
                Ok(()) => {
                    ctx.forms.insert(form.key, form.id);
                }
                Err(ExtractToError::Source(e)) => res = Err(e),
                Err(e) => return Err(e),
            }
        }
        ctx.root_refs.push(res);
    }
    ctx.encoded = None;

    let single_source = queries.iter().any(|q| {
        matches!(
            q.query_type,
            ExtractionQueryType::Page | ExtractionQueryType::XObject
        )
    });
    if single_source && oc_properties.is_none() && xref.has_optional_content_groups() {
        let (reference, lost) =
            ctx.watch(&mut sink, |ctx| write_catalog_entry(OCPROPERTIES, ctx))?;
        if let Some(id) = lost {
            return Err(ExtractionError::Unreadable(id.into()).into());
        }
        oc_properties = Some(reference);
    }
    write_dependencies(pdf, &mut ctx, &mut sink)?;

    if let Some(error) = ctx.error {
        return Err(error.into());
    }
    if let Some(null) = ctx.null {
        let mut chunk = Chunk::with_settings(chunk_settings);
        chunk.indirect(null).primitive(pdf_writer::Null);
        sink.chunk(chunk)?;
    }

    Ok(ExtractionResult {
        chunk: (),
        oc_properties,
        root_refs: ctx.root_refs,
        page_tree_parent_ref: ctx.page_tree_parent_ref,
    })
}

/// The kind of object a page is extracted as.
#[derive(Copy, Clone, Debug)]
pub enum ExtractionQueryType {
    /// Copy a page as a form placed using its page boxes.
    XObject,
    /// Copy a page as a form clipped in its default user space.
    UserSpaceXObject([f64; 4]),
    /// Extract the page as a new page.
    Page,
    /// Copy a stream as a form with the requested placement.
    Form(ObjRef, FormPlacement),
    /// Copy an entry of the document's catalog as an object of its own.
    CatalogEntry(&'static [u8]),
}

/// The `/BBox` and `/Matrix` a form copied by [`ExtractionQuery::new_form`] gets.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct FormPlacement {
    /// `[x0, y0, x1, y1]`.
    pub bbox: [f32; 4],
    /// `[a, b, c, d, e, f]`.
    pub matrix: [f32; 6],
}

/// An extraction query.
#[derive(Copy, Clone, Debug)]
pub struct ExtractionQuery {
    query_type: ExtractionQueryType,
    page_index: usize,
}

impl ExtractionQuery {
    /// Create a new page extraction query with the given page index.
    pub fn new_page(page_index: usize) -> Self {
        Self {
            query_type: ExtractionQueryType::Page,
            page_index,
        }
    }

    /// Copy an appearance as a form with the supplied box, matrix and fallback page resources.
    pub fn new_form(obj: ObjRef, page_index: usize, placement: FormPlacement) -> Self {
        Self {
            query_type: ExtractionQueryType::Form(obj, placement),
            page_index,
        }
    }

    /// Copy the named catalog entry, yielding a null object when absent.
    pub fn new_catalog_entry(key: &'static [u8]) -> Self {
        Self {
            query_type: ExtractionQueryType::CatalogEntry(key),
            page_index: 0,
        }
    }

    /// Copy the page as a form using its effective boxes.
    pub fn new_xobject(page_index: usize) -> Self {
        Self {
            query_type: ExtractionQueryType::XObject,
            page_index,
        }
    }

    /// Copy the page as a form clipped to the supplied box in default user space.
    pub fn new_user_space_xobject(page_index: usize, bbox: [f64; 4]) -> Self {
        Self {
            query_type: ExtractionQueryType::UserSpaceXObject(bbox),
            page_index,
        }
    }
}

/// An error that occurred during page extraction.
#[derive(Debug, Copy, Clone)]
pub enum ExtractionError {
    /// An invalid page index was given.
    InvalidPageIndex(usize),
    /// Non-finite form bounds.
    InvalidBox(usize),
    /// A form query named an object that is not a stream.
    NotAStream(ObjRef),
    /// The content of the page with this index cannot be read whole.
    Content(usize, ContentError),
    /// A listed object used by this page could not be read.
    UnreadablePage(usize, ObjRef),
    /// A listed object used to enumerate pages could not be read.
    UnreadablePageTree(ObjRef),
    /// A stream the copy needs cannot be decrypted whole.
    StreamData(ObjRef, DecodeFailure),
    /// An object the copy needs is listed in the file but cannot be parsed.
    Unreadable(ObjRef),
}

/// The result of an extraction.
#[derive(Debug)]
pub struct ExtractionResult<C = Chunk> {
    /// The chunk containing all objects as well as their dependencies.
    pub chunk: C,
    /// Optional content properties for a single-source catalog.
    pub oc_properties: Option<Ref>,
    /// The root references of the pages/XObject, one for each extraction query.
    pub root_refs: Vec<Result<Ref, ExtractionError>>,
    /// The reference to the page tree parent that was generated.
    pub page_tree_parent_ref: Ref,
}

impl<C> ExtractionResult<C> {
    /// Set the page tree and optional content properties of a single-source catalog.
    pub fn write_catalog(&self, catalog: &mut pdf_writer::writers::Catalog<'_>) {
        catalog.pages(self.page_tree_parent_ref);
        if let Some(id) = self.oc_properties {
            catalog.pair(Name(OCPROPERTIES), id);
        }
    }
}

type Candidate = (ObjRef, Ref);

enum Candidates {
    First(Candidate),
    Fingerprints(hash::Map<u64, Candidate>),
}

#[derive(Default)]
struct ContentCache<'a> {
    last: Option<(hayro_syntax::page::StoredContents<'a>, Rc<Vec<u8>>)>,
}

struct ExtractionContext<'a> {
    completed: Vec<Chunk>,
    copies: hash::Map<ContentKey<'a>, Ref>,
    null: Option<Ref>,
    nothing: Option<Ref>,
    to_copy: Vec<(ObjRef, Ref, usize)>,
    page: usize,
    shared_streams: hash::Map<(Vec<u8>, usize), Candidates>,
    forms: hash::Map<FormKey<'a>, Ref>,
    page_forms: hash::Map<(PageKey<'a>, Placement), Result<Ref, ContentError>>,
    resource_categories: hash::Map<ContentKey<'a>, Ref>,
    error: Option<ExtractionError>,
    root_refs: Vec<Result<Ref, ExtractionError>>,
    pdf: &'a Pdf,
    new_ref: Box<dyn FnMut() -> Ref + 'a>,
    page_contents: hash::Map<PageKey<'a>, Ref>,
    encoded: Option<ContentCache<'a>>,
    page_tree_parent_ref: Ref,
    chunk_settings: ChunkSettings,
}

impl<'a> ExtractionContext<'a> {
    fn new(
        mut new_ref: Box<dyn FnMut() -> Ref + 'a>,
        pdf: &'a Pdf,
        chunk_settings: ChunkSettings,
        reuse_content: bool,
    ) -> Self {
        let page_tree_parent_ref = new_ref();
        Self {
            completed: Vec::new(),
            copies: hash::Map::default(),
            null: None,
            nothing: None,
            to_copy: Vec::new(),
            page: 0,
            shared_streams: hash::Map::default(),
            forms: hash::Map::default(),
            page_forms: hash::Map::default(),
            resource_categories: hash::Map::default(),
            error: None,
            pdf,
            new_ref,
            page_contents: hash::Map::default(),
            encoded: reuse_content.then(ContentCache::default),
            root_refs: Vec::new(),
            page_tree_parent_ref,
            chunk_settings,
        }
    }

    fn watch<T>(
        &mut self,
        sink: &mut Sink<'_, impl io::Write>,
        read: impl FnOnce(&mut Self) -> T,
    ) -> io::Result<(T, hayro_syntax::lost::Lost)> {
        let result = self.pdf.xref().watch(|| read(self));
        self.flush(sink)?;
        Ok(result)
    }

    fn read_page<T>(&mut self, read: impl FnOnce(&mut Self) -> T) -> T {
        let (result, lost) = self.pdf.xref().watch(|| read(self));
        if let Some(id) = lost {
            self.fail(ExtractionError::UnreadablePage(self.page, id.into()));
        }
        result
    }

    fn flush(&mut self, sink: &mut Sink<'_, impl io::Write>) -> io::Result<()> {
        // A sink may itself read the source, independently of this extraction.
        for chunk in self.completed.drain(..) {
            sink.chunk(chunk)?;
        }
        Ok(())
    }

    pub(crate) fn new_ref(&mut self) -> Ref {
        (self.new_ref)()
    }

    pub(crate) fn null(&mut self) -> Ref {
        if let Some(null) = self.null {
            return null;
        }
        let null = self.new_ref();
        self.null = Some(null);
        null
    }

    pub(crate) fn nothing(&mut self) -> Ref {
        if let Some(nothing) = self.nothing {
            return nothing;
        }
        let nothing = self.new_ref();
        self.nothing = Some(nothing);
        nothing
    }

    pub(crate) fn fail(&mut self, error: ExtractionError) {
        self.error.get_or_insert(error);
    }
}

fn write_catalog_entry(key: &[u8], ctx: &mut ExtractionContext<'_>) -> Ref {
    let xref = ctx.pdf.xref();
    let Some(catalog) = xref.get::<Dict<'_>>(xref.root_id()) else {
        return ctx.null();
    };
    let Some(value) = catalog.get_written(key) else {
        return ctx.null();
    };
    if let Written::Ref(r) = value {
        return primitive::target(r, ctx);
    }
    let copy = ctx.new_ref();
    let mut chunk = Chunk::with_settings(ctx.chunk_settings);
    primitive::write(&value, chunk.indirect(copy), ctx);
    ctx.completed.push(chunk);
    copy
}

fn write_dependencies(
    pdf: &Pdf,
    ctx: &mut ExtractionContext<'_>,
    sink: &mut Sink<'_, impl io::Write>,
) -> Result<(), ExtractToError> {
    while let Some((source, copy, page)) = ctx.to_copy.pop() {
        ctx.page = page;
        let object = ctx.read_page(|_| pdf.xref().written(source.into()));
        let Some(object) = object else {
            ctx.fail(ExtractionError::Unreadable(source));
            continue;
        };
        if let Written::Stream(stream) = object {
            match sink.copy_stream(ctx, copy, source, &stream, None) {
                Ok(()) => {}
                Err(ExtractToError::Source(e)) => ctx.fail(e),
                Err(e) => return Err(e),
            }
        } else {
            let mut chunk = Chunk::with_settings(ctx.chunk_settings);
            ctx.read_page(|ctx| primitive::write(&object, chunk.indirect(copy), ctx));
            sink.chunk(chunk)?;
        }
    }
    Ok(())
}

/// Extracts the given pages into a new PDF.
#[doc(hidden)]
pub fn extract_pages_to_pdf(hayro_pdf: &Pdf, page_indices: &[usize]) -> Vec<u8> {
    let mut pdf = pdf_writer::Pdf::new();
    let mut next_ref = Ref::new(1);
    let requests = page_indices
        .iter()
        .map(|i| ExtractionQuery {
            query_type: ExtractionQueryType::Page,
            page_index: *i,
        })
        .collect::<Vec<_>>();

    let catalog_id = next_ref.bump();

    let extracted = extract(
        hayro_pdf,
        Box::new(|| next_ref.bump()),
        ChunkSettings::default(),
        &requests,
    )
    .unwrap();
    extracted.write_catalog(&mut pdf.catalog(catalog_id));
    let count = extracted.root_refs.len();
    pdf.pages(extracted.page_tree_parent_ref)
        .kids(extracted.root_refs.iter().map(|r| r.unwrap()))
        .count(count as i32);
    pdf.extend(&extracted.chunk);

    pdf.finish()
}

/// Extracts the given pages as XObjects into a new PDF.
#[doc(hidden)]
pub fn extract_pages_as_xobject_to_pdf(hayro_pdf: &Pdf, page_indices: &[usize]) -> Vec<u8> {
    let hayro_pages = hayro_pdf.pages();
    let page_list = hayro_pages.as_ref();

    let mut pdf = pdf_writer::Pdf::new();
    let mut next_ref = Ref::new(1);

    let catalog_id = next_ref.bump();
    let requests = page_indices
        .iter()
        .map(|i| ExtractionQuery {
            query_type: ExtractionQueryType::XObject,
            page_index: *i,
        })
        .collect::<Vec<_>>();

    let extracted = extract(
        hayro_pdf,
        Box::new(|| next_ref.bump()),
        ChunkSettings::default(),
        &requests,
    )
    .unwrap();

    extracted.write_catalog(&mut pdf.catalog(catalog_id));
    let mut page_refs = vec![];

    for (x_object_ref, page_idx) in extracted.root_refs.iter().zip(page_indices) {
        let page = &page_list[*page_idx];
        let render_dimensions = page.render_dimensions();

        let mut content = Content::new();
        content.x_object(Name(b"O1"));

        let finished = content.finish();

        let page_id = next_ref.bump();
        let stream_id = next_ref.bump();
        page_refs.push(page_id);

        let mut page = pdf.page(page_id);
        page.resources()
            .x_objects()
            .pair(Name(b"O1"), x_object_ref.unwrap());
        page.media_box(Rect::new(
            0.0,
            0.0,
            render_dimensions.0,
            render_dimensions.1,
        ));
        page.parent(extracted.page_tree_parent_ref);
        page.contents(stream_id);
        page.finish();

        pdf.stream(stream_id, finished.as_slice());
    }

    let count = extracted.root_refs.len();
    pdf.pages(extracted.page_tree_parent_ref)
        .kids(page_refs)
        .count(count as i32);
    pdf.extend(&extracted.chunk);

    pdf.finish()
}

fn write_page<'a>(
    page: &Page<'a>,
    page_ref: Ref,
    page_idx: usize,
    ctx: &mut ExtractionContext<'a>,
) -> Result<(), ExtractionError> {
    drawn_with(page, ctx);
    let mut chunk = Chunk::with_settings(ctx.chunk_settings);
    let key = page.key();
    let stream_ref = if let Some(cached) = ctx.page_contents.get(&key) {
        *cached
    } else {
        let content = encoded_content(page, ctx.encoded.as_mut())
            .map_err(|e| ExtractionError::Content(page_idx, e))?;
        let stream_ref = ctx.new_ref();

        chunk
            .stream(stream_ref, &content)
            .filter(Filter::FlateDecode);
        ctx.page_contents.insert(key, stream_ref);

        stream_ref
    };

    let mut pdf_page = chunk.page(page_ref);

    pdf_page
        .media_box(convert_rect(&page.media_box()))
        .crop_box(convert_rect(&page.crop_box()))
        .rotate(match page.rotation() {
            Rotation::None => 0,
            Rotation::Horizontal => 90,
            Rotation::Flipped => 180,
            Rotation::FlippedHorizontal => 270,
        })
        .parent(ctx.page_tree_parent_ref)
        .contents(stream_ref);

    let raw_dict = page.raw();

    if let Some(group) = raw_dict.get_written(GROUP) {
        primitive::write(&group, pdf_page.insert(Name(GROUP)), ctx);
    }

    serialize_resources(page.resources(), ctx, &mut pdf_page);

    pdf_page.finish();

    ctx.completed.push(chunk);

    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Placement {
    /// By hayro's reading of the page's boxes.
    Boxes,
    /// In the page's user space, clipped to this box, its numbers' bits.
    UserSpace([u64; 4]),
}

fn write_xobject<'a>(
    page: &Page<'a>,
    page_idx: usize,
    bbox: Option<[f64; 4]>,
    ctx: &mut ExtractionContext<'a>,
) -> Result<Ref, ExtractionError> {
    if bbox.is_some_and(|b| b.iter().any(|x| !x.is_finite())) {
        return Err(ExtractionError::InvalidBox(page_idx));
    }
    drawn_with(page, ctx);
    let placement = bbox.map_or(Placement::Boxes, |bbox| {
        Placement::UserSpace(bbox.map(f64::to_bits))
    });
    let key = (page.key(), placement);
    let copy = match ctx.page_forms.get(&key) {
        Some(copy) => *copy,
        None => {
            let copy = encoded_content(page, ctx.encoded.as_mut())
                .map(|content| copy_xobject(page, bbox, &content, ctx));
            ctx.page_forms.insert(key, copy);
            copy
        }
    };
    copy.map_err(|e| ExtractionError::Content(page_idx, e))
}

fn copy_xobject<'a>(
    page: &Page<'a>,
    bbox: Option<[f64; 4]>,
    encoded_stream: &[u8],
    ctx: &mut ExtractionContext<'a>,
) -> Ref {
    let xobj_ref = ctx.new_ref();
    let mut chunk = Chunk::with_settings(ctx.chunk_settings);
    let mut x_object = chunk.form_xobject(xobj_ref, encoded_stream);
    x_object.deref_mut().filter(Filter::FlateDecode);

    if let Some(coords) = bbox {
        let mut array = x_object.insert(Name(b"BBox")).array();
        for coord in coords {
            array.item(
                pdf_writer::NumberToken::new(coord.to_string().as_bytes())
                    .expect("finite coordinate"),
            );
        }
    } else {
        let bbox = page.crop_box();
        let initial_transform = page.initial_transform(false);

        x_object.bbox(Rect::new(
            bbox.x0 as f32,
            bbox.y0 as f32,
            bbox.x1 as f32,
            bbox.y1 as f32,
        ));

        let i = initial_transform.as_coeffs();
        x_object.matrix([
            i[0] as f32,
            i[1] as f32,
            i[2] as f32,
            i[3] as f32,
            i[4] as f32,
            i[5] as f32,
        ]);
    }

    serialize_resources(page.resources(), ctx, &mut x_object);

    let raw_dict = page.raw();

    if let Some(group) = raw_dict.get_written(GROUP) {
        primitive::write(&group, x_object.insert(Name(GROUP)), ctx);
    }

    x_object.finish();
    ctx.completed.push(chunk);

    xobj_ref
}

fn encoded_content<'a>(
    page: &Page<'a>,
    cache: Option<&mut ContentCache<'a>>,
) -> Result<Rc<Vec<u8>>, ContentError> {
    const MAX_CACHED_BYTES: usize = 16 << 20;
    let Some(cache) = cache else {
        return encode_page_stream(page);
    };
    let key = page.stored_contents();
    if let (Some(key), Some((cached, bytes))) = (&key, &cache.last)
        && cached == key
    {
        return Ok(Rc::clone(bytes));
    }
    cache.last = None;
    let bytes = encode_page_stream(page)?;
    if bytes.len() <= MAX_CACHED_BYTES {
        cache.last = key.map(|k| (k, Rc::clone(&bytes)));
    }
    Ok(bytes)
}

fn encode_page_stream(page: &Page<'_>) -> Result<Rc<Vec<u8>>, ContentError> {
    use std::io::Write;
    let mut encoder = encoder();
    page.try_page_stream_to(&mut |data| encoder.write_all(data).unwrap())?;
    Ok(Rc::new(encoder.finish().unwrap()))
}

type FormKey<'a> = (ContentKey<'a>, [u32; 10], Option<PageKey<'a>>);

struct PreparedForm<'a> {
    key: FormKey<'a>,
    id: Ref,
    source: ObjRef,
    stream: Stream<'a>,
    placement: FormPlacement,
    inherit_resources: bool,
}

fn prepare_form<'a>(
    obj: ObjRef,
    placement: FormPlacement,
    page: &Page<'a>,
    ctx: &mut ExtractionContext<'a>,
    pending: &mut Option<PreparedForm<'a>>,
) -> Result<Ref, ExtractionError> {
    // Read as `Object` first: a dictionary read as a stream may pick up the data of a
    // stream after it in the file.
    let xref = ctx.pdf.xref();
    let Some(Object::Stream(stream)) = xref.get::<Object<'_>>(obj.into()) else {
        return Err(ExtractionError::NotAStream(obj));
    };
    // Read, so listed where it can be read.
    let body = xref
        .content_key(obj.into())
        .ok_or(ExtractionError::NotAStream(obj))?;
    // What a renderer draws the stream with: its own resources if they are a
    // dictionary, the page's otherwise.
    let own_resources = stream.dict().get::<Dict<'_>>(RESOURCES).is_some();
    if !own_resources {
        drawn_with(page, ctx);
    }
    let mut bits = [0; 10];
    for (b, v) in bits
        .iter_mut()
        .zip(placement.bbox.iter().chain(&placement.matrix))
    {
        *b = v.to_bits();
    }
    let key = (body, bits, (!own_resources).then(|| page.key()));
    if let Some(form_ref) = ctx.forms.get(&key) {
        return Ok(*form_ref);
    }
    let form_ref = ctx.new_ref();
    *pending = Some(PreparedForm {
        key,
        id: form_ref,
        source: obj,
        stream,
        placement,
        inherit_resources: !own_resources,
    });
    Ok(form_ref)
}

fn drawn_with(page: &Page<'_>, ctx: &ExtractionContext<'_>) {
    ctx.pdf.xref().note(page.unreadable());
}

fn serialize_resources<'a>(
    resources: &Resources<'a>,
    ctx: &mut ExtractionContext<'a>,
    writer: &mut pdf_writer::Dict<'_>,
) {
    resource_entries(resources, ctx, writer.insert(Name(RESOURCES)).dict());
}

fn resource_entries<'a>(
    resources: &Resources<'a>,
    ctx: &mut ExtractionContext<'a>,
    mut output: pdf_writer::Dict<'_>,
) {
    let categories = [
        (&resources.ext_g_states, EXT_G_STATE),
        (&resources.shadings, SHADING),
        (&resources.patterns, PATTERN),
        (&resources.x_objects, XOBJECT),
        (&resources.color_spaces, COLORSPACE),
        (&resources.fonts, FONT),
        (&resources.properties, PROPERTIES),
    ];
    for (category, name) in categories {
        if !category.is_empty() {
            output.pair(Name(name), category_copy(category, ctx));
        }
    }
}

fn category_copy<'a>(category: &Dict<'a>, ctx: &mut ExtractionContext<'a>) -> Ref {
    let key = category.content_key();
    if let Some(copy) = ctx.resource_categories.get(&key) {
        return *copy;
    }
    let copy = ctx.new_ref();
    ctx.resource_categories.insert(key, copy);
    let mut chunk = Chunk::with_settings(ctx.chunk_settings);
    let mut output = chunk.indirect(copy).dict();
    for (name, obj) in category.written() {
        primitive::write(&obj, output.insert(Name(name.deref())), ctx);
    }
    output.finish();
    ctx.completed.push(chunk);
    copy
}

/// Compress bytes for a `FlateDecode` stream.
pub fn deflate_encode(data: &[u8]) -> Vec<u8> {
    use std::io::Write;

    let mut e = encoder();
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

fn encoder() -> ZlibEncoder<Vec<u8>> {
    const COMPRESSION_LEVEL: u32 = 4;
    ZlibEncoder::new(Vec::new(), Compression::new(COMPRESSION_LEVEL))
}

fn convert_rect(hy_rect: &hayro_syntax::object::Rect) -> Rect {
    Rect::new(
        hy_rect.x0 as f32,
        hy_rect.y0 as f32,
        hy_rect.x1 as f32,
        hy_rect.y1 as f32,
    )
}
