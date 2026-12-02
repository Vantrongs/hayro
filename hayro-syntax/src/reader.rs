use crate::object::ObjectIdentifier;
use crate::sync::Arc;
use crate::trivia::{Comment, is_white_space_character};
use crate::xref::XRef;
use smallvec::{SmallVec, smallvec};

pub use crate::byte_reader::Reader;

/// Extension trait for the `Reader` struct.
pub trait ReaderExt<'a> {
    fn read<T: Readable<'a>>(&mut self, ctx: &ReaderContext<'a>) -> Option<T>;
    fn read_with_context<T: Readable<'a>>(&mut self, ctx: &ReaderContext<'a>) -> Option<T>;
    fn read_without_context<T: Readable<'a>>(&mut self) -> Option<T>;
    fn read_indirect<T: Readable<'a>>(&mut self, ctx: &ReaderContext<'a>) -> Option<T>;
    fn skip<T: Skippable>(&mut self, is_content_stream: bool) -> Option<&'a [u8]>;
    fn skip_with_depth<T: Skippable>(
        &mut self,
        is_content_stream: bool,
        depth: usize,
    ) -> Option<&'a [u8]>;
    fn skip_white_spaces(&mut self);
    fn read_white_space(&mut self) -> Option<()>;
    fn read_eol(&mut self) -> Option<()>;
    fn skip_white_spaces_and_comments(&mut self);
}

impl<'a> ReaderExt<'a> for Reader<'a> {
    #[inline]
    fn read<T: Readable<'a>>(&mut self, ctx: &ReaderContext<'a>) -> Option<T> {
        let old_offset = self.offset;

        T::read(self, ctx).or_else(|| {
            self.offset = old_offset;

            None
        })
    }

    #[inline]
    fn read_with_context<T: Readable<'a>>(&mut self, ctx: &ReaderContext<'a>) -> Option<T> {
        self.read::<T>(ctx)
    }

    #[inline]
    fn read_without_context<T: Readable<'a>>(&mut self) -> Option<T> {
        self.read::<T>(ReaderContext::dummy_ref())
    }

    #[inline]
    fn read_indirect<T: Readable<'a>>(&mut self, ctx: &ReaderContext<'a>) -> Option<T> {
        let old_offset = self.offset;

        T::read_indirect(self, ctx).or_else(|| {
            self.offset = old_offset;

            None
        })
    }

    #[inline]
    fn skip<T: Skippable>(&mut self, is_content_stream: bool) -> Option<&'a [u8]> {
        self.skip_with_depth::<T>(is_content_stream, 0)
    }

    #[inline]
    fn skip_with_depth<T: Skippable>(
        &mut self,
        is_content_stream: bool,
        depth: usize,
    ) -> Option<&'a [u8]> {
        let old_offset = self.offset;

        T::skip_with_depth(self, is_content_stream, depth).or_else(|| {
            self.offset = old_offset;
            None
        })?;

        self.data.get(old_offset..self.offset)
    }

    #[inline]
    fn skip_white_spaces(&mut self) {
        while let Some(b) = self.peek_byte() {
            if is_white_space_character(b) {
                self.forward();
            } else {
                return;
            }
        }
    }

    #[inline]
    fn read_white_space(&mut self) -> Option<()> {
        if is_white_space_character(self.peek_byte()?) {
            let w = self.read_byte()?;

            if w == b'\r' && self.peek_byte().is_some_and(|b| b == b'\n') {
                self.read_byte()?;
            }

            return Some(());
        }

        None
    }

    #[inline]
    fn read_eol(&mut self) -> Option<()> {
        match self.peek_byte()? {
            b'\n' => self.forward(),
            b'\r' => {
                self.forward();
                let _ = self.forward_if(|b| b == b'\n');
            }
            _ => return None,
        }

        Some(())
    }

    #[inline]
    fn skip_white_spaces_and_comments(&mut self) {
        skip_white_spaces_and_comments_in(self, &Unknown);
    }
}

pub(crate) trait Ends {
    fn string_end(&self, start: usize) -> Option<Option<usize>>;
    fn comment_end(&self, start: usize) -> Option<usize>;
    fn read(&self, len: usize);
}

pub(crate) struct Unknown;

impl Ends for Unknown {
    #[inline(always)]
    fn string_end(&self, _: usize) -> Option<Option<usize>> {
        None
    }

    #[inline(always)]
    fn comment_end(&self, _: usize) -> Option<usize> {
        None
    }

    #[inline(always)]
    fn read(&self, _: usize) {}
}

#[inline]
pub(crate) fn skip_white_spaces_and_comments_in(r: &mut Reader<'_>, ends: &impl Ends) {
    while let Some(b) = r.peek_byte() {
        if is_white_space_character(b) {
            r.forward();
        } else if b == b'%' {
            Comment::skip_in(r, ends);
        } else {
            return;
        }
    }
}

#[derive(Clone, Debug)]
struct ReaderContextData<'a> {
    xref: &'a XRef,
    attempt: Option<crate::evidence::Evidence>,
    in_content_stream: bool,
    in_object_stream: bool,
    obj_number: Option<ObjectIdentifier>,
    lookup_id: Option<ObjectIdentifier>,
    storage: core::ops::Range<usize>,
    cut: Option<u8>,
    parent_chain: SmallVec<[ObjectIdentifier; 8]>,
}

#[derive(Clone, Debug)]
enum ReaderContextInner<'a> {
    Shared(Arc<ReaderContextData<'a>>),
    Dummy { in_content_stream: bool },
}

/// Context for reading PDF objects.
#[derive(Clone, Debug)]
pub struct ReaderContext<'a>(ReaderContextInner<'a>);

impl<'a> ReaderContext<'a> {
    pub(crate) fn new(xref: &'a XRef, in_content_stream: bool) -> Self {
        Self(ReaderContextInner::Shared(Arc::new(ReaderContextData {
            xref,
            attempt: None,
            in_content_stream,
            obj_number: None,
            lookup_id: None,
            in_object_stream: false,
            storage: 0..0,
            cut: None,
            parent_chain: smallvec![],
        })))
    }

    pub(crate) fn bootstrap(attempt: Option<&crate::evidence::Evidence>) -> Self {
        let Some(attempt) = attempt else {
            return Self::dummy();
        };
        let mut ctx = Self::new(XRef::dummy(), false);
        if let ReaderContextInner::Shared(inner) = &mut ctx.0 {
            Arc::make_mut(inner).attempt = Some(attempt.clone());
        }
        ctx
    }

    pub(crate) fn evidence(&self) -> Option<&crate::evidence::Evidence> {
        match &self.0 {
            ReaderContextInner::Shared(inner) => {
                inner.attempt.as_ref().or_else(|| inner.xref.evidence())
            }
            _ => None,
        }
    }

    pub fn dummy() -> Self {
        Self(ReaderContextInner::Dummy {
            in_content_stream: false,
        })
    }

    pub(crate) fn rooted(&self, keep_body: bool) -> Self {
        let mut result = self.clone();
        if let ReaderContextInner::Shared(inner) = &mut result.0
            && inner.parent_chain.len() > usize::from(keep_body)
        {
            let body = keep_body.then(|| *inner.parent_chain.last().unwrap());
            Arc::make_mut(inner).parent_chain = body.into_iter().collect();
        }
        result
    }
    pub(crate) fn mark_storage(&mut self, bytes: &[u8]) {
        if let ReaderContextInner::Shared(inner) = &mut self.0 {
            let start = bytes.as_ptr() as usize;
            Arc::make_mut(inner).storage = start..start + bytes.len();
        }
    }

    pub(crate) fn set_cut(&mut self, cut: Option<u8>) {
        if let ReaderContextInner::Shared(inner) = &mut self.0 {
            Arc::make_mut(inner).cut = cut;
        }
    }
    pub(crate) fn cut(&self) -> Option<u8> {
        match &self.0 {
            ReaderContextInner::Shared(inner) => inner.cut,
            _ => None,
        }
    }
    pub(crate) fn stored(&self, bytes: &[u8]) -> bool {
        let ReaderContextInner::Shared(inner) = &self.0 else {
            return false;
        };
        let start = bytes.as_ptr() as usize;
        !inner.in_content_stream
            && inner.storage.start <= start
            && start + bytes.len() <= inner.storage.end
    }

    pub(crate) fn dummy_ref() -> &'static Self {
        &Self(ReaderContextInner::Dummy {
            in_content_stream: true,
        })
    }

    #[inline]
    pub(crate) fn xref(&self) -> &'a XRef {
        match &self.0 {
            ReaderContextInner::Shared(inner) => inner.xref,
            ReaderContextInner::Dummy { .. } => XRef::dummy(),
        }
    }

    #[inline]
    pub(crate) fn in_content_stream(&self) -> bool {
        match &self.0 {
            ReaderContextInner::Shared(inner) => inner.in_content_stream,
            ReaderContextInner::Dummy { in_content_stream } => *in_content_stream,
        }
    }

    #[inline]
    pub(crate) fn in_object_stream(&self) -> bool {
        match &self.0 {
            ReaderContextInner::Shared(inner) => inner.in_object_stream,
            ReaderContextInner::Dummy { .. } => false,
        }
    }

    #[inline]
    pub(crate) fn obj_number(&self) -> Option<ObjectIdentifier> {
        match &self.0 {
            ReaderContextInner::Shared(inner) => inner.obj_number,
            ReaderContextInner::Dummy { .. } => None,
        }
    }

    #[inline]
    pub(crate) fn lookup_id(&self) -> Option<ObjectIdentifier> {
        match &self.0 {
            ReaderContextInner::Shared(inner) => inner.lookup_id.or(inner.obj_number),
            ReaderContextInner::Dummy { .. } => None,
        }
    }

    pub(crate) fn set_lookup_id(&mut self, id: ObjectIdentifier) {
        if let ReaderContextInner::Shared(inner) = &mut self.0 {
            Arc::make_mut(inner).lookup_id = Some(id);
        }
    }

    pub(crate) fn set_obj_number(&mut self, id: ObjectIdentifier) {
        match &mut self.0 {
            ReaderContextInner::Shared(inner) => Arc::make_mut(inner).obj_number = Some(id),
            ReaderContextInner::Dummy { .. } => {}
        }
    }

    #[inline]
    pub(crate) fn set_in_content_stream(&mut self, val: bool) {
        match &mut self.0 {
            ReaderContextInner::Shared(inner) => Arc::make_mut(inner).in_content_stream = val,
            ReaderContextInner::Dummy { in_content_stream } => *in_content_stream = val,
        }
    }

    #[inline]
    pub(crate) fn set_in_object_stream(&mut self, val: bool) {
        match &mut self.0 {
            ReaderContextInner::Shared(inner) => Arc::make_mut(inner).in_object_stream = val,
            ReaderContextInner::Dummy { .. } => {}
        }
    }

    #[inline]
    pub(crate) fn parent_chain_contains(&self, id: &ObjectIdentifier) -> bool {
        match &self.0 {
            ReaderContextInner::Shared(inner) => inner.parent_chain.contains(id),
            ReaderContextInner::Dummy { .. } => false,
        }
    }

    #[inline]
    pub(crate) fn parent_chain_push(&mut self, id: ObjectIdentifier) {
        match &mut self.0 {
            ReaderContextInner::Shared(inner) => Arc::make_mut(inner).parent_chain.push(id),
            ReaderContextInner::Dummy { .. } => {}
        }
    }
}

pub trait Readable<'a>: Sized {
    const HANDLES_TYPE_MISMATCH: bool = false;

    fn read(r: &mut Reader<'a>, ctx: &ReaderContext<'a>) -> Option<Self>;
    fn read_indirect(r: &mut Reader<'a>, ctx: &ReaderContext<'a>) -> Option<Self> {
        Self::read(r, ctx)
    }
    fn from_bytes_impl(b: &'a [u8]) -> Option<Self> {
        let mut r = Reader::new(b);
        Self::read_indirect(&mut r, &ReaderContext::dummy())
    }
}

pub trait Skippable {
    fn skip(r: &mut Reader<'_>, is_content_stream: bool) -> Option<()>;

    fn skip_with_depth(r: &mut Reader<'_>, is_content_stream: bool, _: usize) -> Option<()> {
        Self::skip(r, is_content_stream)
    }
}
