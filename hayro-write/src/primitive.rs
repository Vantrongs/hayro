use crate::{Candidates, ExtractionContext, ExtractionError};
use hayro_syntax::Filter;
use hayro_syntax::hash;
use hayro_syntax::object;
use hayro_syntax::object::dict::keys::{
    AF, DECODE_PARMS, DP, FILTER, LAST_MODIFIED, LENGTH, METADATA, OPI, PIECE_INFO, PT_DATA, REF,
    STRUCT_PARENT, STRUCT_PARENTS,
};
use hayro_syntax::object::stream::DecryptedReader;
use hayro_syntax::object::{Array, MaybeRef, ObjectIdentifier, Stream, Written};
use hayro_syntax::object::{Object, dict};
use pdf_writer::{Chunk, Dict, Finish, NumberToken, Obj, Ref};
use std::collections::hash_map::Entry;
use std::convert::Infallible;
use std::hash::{BuildHasher, Hasher};
use std::ops::Deref;
use std::sync::LazyLock;

static IGNORE_KEYS: LazyLock<hash::Set<&'static [u8]>> = LazyLock::new(|| {
    let mut m = hash::Set::default();

    m.insert(METADATA);
    m.insert(STRUCT_PARENT);
    m.insert(AF);
    m.insert(PT_DATA);
    m.insert(REF);
    m.insert(LAST_MODIFIED);
    m.insert(PIECE_INFO);
    m.insert(STRUCT_PARENTS);
    m.insert(OPI);

    m
});

pub(crate) fn target<'a>(source: object::ObjRef, ctx: &mut ExtractionContext<'a>) -> Ref {
    let pdf = ctx.pdf;
    let id = ObjectIdentifier::new(source.obj_number, source.gen_number);
    let Some(body) = pdf.xref().content_key(id) else {
        return ctx.nothing();
    };
    if let Some(copy) = ctx.copies.get(&body) {
        return *copy;
    }
    let copy = first_target(source, ctx).unwrap_or_else(|| ctx.null());
    ctx.copies.insert(body, copy);
    copy
}

fn first_target(source: object::ObjRef, ctx: &mut ExtractionContext<'_>) -> Option<Ref> {
    let pdf = ctx.pdf;
    let id = ObjectIdentifier::new(source.obj_number, source.gen_number);
    let object = pdf.xref().get::<Object<'_>>(id)?;
    if let Object::Stream(stream) = &object
        && !refers(stream.dict(), STREAM_KEYS)
    {
        return match share_stream(source, stream, ctx) {
            Ok(copy) => Some(copy),
            Err(error) => {
                ctx.fail(error);
                None
            }
        };
    }
    let copy = ctx.new_ref();
    ctx.to_copy.push((source, copy, ctx.page));
    Some(copy)
}

fn share_stream(
    source: object::ObjRef,
    stream: &Stream<'_>,
    ctx: &mut ExtractionContext<'_>,
) -> Result<Ref, ExtractionError> {
    let reader = stream
        .decrypted_reader()
        .map_err(|e| ExtractionError::StreamData(source, e))?;
    let pdf = ctx.pdf;
    let open = |id: object::ObjRef| {
        pdf.xref()
            .get::<Stream<'_>>(id.into())
            .ok_or(ExtractionError::Unreadable(id))?
            .decrypted_reader()
            .map_err(|e| ExtractionError::StreamData(id, e))
    };
    let mut scratch = Chunk::new();
    let mut dict = scratch.indirect(Ref::new(1)).dict();
    let Ok(()) = stream_entries(stream, &mut dict, ctx, &[]);
    dict.finish();
    let state = ctx.shared_streams.hasher().clone();
    let group = ctx
        .shared_streams
        .entry((scratch.as_bytes().to_vec(), reader.remaining()));
    let copy = match group {
        Entry::Vacant(slot) => {
            let copy = (ctx.new_ref)();
            slot.insert(Candidates::First((source, copy)));
            copy
        }
        Entry::Occupied(slot) => {
            let group = slot.into_mut();
            if let Candidates::First(first) = *group {
                let mut hashes = hash::Map::default();
                hashes.insert(fingerprint(open(first.0)?, &state), first);
                *group = Candidates::Fingerprints(hashes);
            }
            let Candidates::Fingerprints(hashes) = group else {
                unreachable!()
            };
            match hashes.entry(fingerprint(reader, &state)) {
                Entry::Vacant(entry) => {
                    let copy = (ctx.new_ref)();
                    entry.insert((source, copy));
                    copy
                }
                Entry::Occupied(entry) => {
                    let (other, copy) = *entry.get();
                    if same_bytes(open(other)?, open(source)?) {
                        return Ok(copy);
                    }
                    (ctx.new_ref)()
                }
            }
        }
    };
    ctx.to_copy.push((source, copy, ctx.page));
    Ok(copy)
}

pub(crate) const BLOCK: usize = 8 << 10;

fn fingerprint(mut reader: DecryptedReader<'_>, state: &hash::State) -> u64 {
    let mut hasher = state.build_hasher();
    let mut block = [0; BLOCK];
    while reader.remaining() != 0 {
        hasher.write(reader.read_block(&mut block));
    }
    Hasher::finish(&hasher)
}

fn same_bytes(mut a: DecryptedReader<'_>, mut b: DecryptedReader<'_>) -> bool {
    let (mut left, mut right) = ([0; BLOCK], [0; BLOCK]);
    while a.remaining() != 0 {
        if a.read_block(&mut left) != b.read_block(&mut right) {
            return false;
        }
    }
    b.remaining() == 0
}

fn refers(dict: &dict::Dict<'_>, skip: &[&[u8]]) -> bool {
    fn object_refers(object: &MaybeRef<Object<'_>>) -> bool {
        match object {
            MaybeRef::Ref(_) => true,
            MaybeRef::NotRef(Object::Dict(dict)) => refers(dict, &[]),
            MaybeRef::NotRef(Object::Array(array)) => array.raw_iter().any(|o| object_refers(&o)),
            MaybeRef::NotRef(_) => false,
        }
    }

    dict.entries().any(|(name, value)| {
        !IGNORE_KEYS.contains(name.deref())
            && !skip.contains(&name.deref())
            && object_refers(&value)
    })
}

pub(crate) fn write(value: &Written<'_>, obj: Obj<'_>, ctx: &mut ExtractionContext<'_>) {
    match value {
        Written::Ref(r) => obj.primitive(target(*r, ctx)),
        Written::Null => obj.primitive(pdf_writer::Null),
        Written::Boolean(b) => obj.primitive(*b),
        Written::Number(token) => obj.primitive(
            NumberToken::new(token).expect("a number is read from digits, signs and points"),
        ),
        Written::String(s) => obj.primitive(pdf_writer::Str(s.as_ref())),
        Written::Name(n) => obj.primitive(pdf_writer::Name(n.deref())),
        Written::Dict(d) => {
            let Ok(()) = write_dict(d, &mut obj.dict(), ctx, &[]);
        }
        Written::Array(a) => {
            let mut out = obj.array();
            for item in a.written() {
                write(&item, out.push(), ctx);
            }
        }
        // Only indirect objects can be streams.
        Written::Stream(_) => unreachable!(),
    }
}

pub(crate) const STREAM_KEYS: &[&[u8]] = &[LENGTH];

pub(crate) trait Entries {
    type Error;
    fn entry(&mut self, name: pdf_writer::Name<'_>) -> Result<Obj<'_>, Self::Error>;
}

impl Entries for Dict<'_> {
    type Error = Infallible;
    fn entry(&mut self, name: pdf_writer::Name<'_>) -> Result<Obj<'_>, Infallible> {
        Ok(self.insert(name))
    }
}

impl Entries for pdf_writer::StreamDict<'_> {
    type Error = std::io::Error;
    fn entry(&mut self, name: pdf_writer::Name<'_>) -> std::io::Result<Obj<'_>> {
        self.insert(name)
    }
}

fn write_dict<D: Entries>(
    hayro_dict: &dict::Dict<'_>,
    pdf_dict: &mut D,
    ctx: &mut ExtractionContext<'_>,
    skip: &[&[u8]],
) -> Result<(), D::Error> {
    for (name, val) in hayro_dict.written() {
        if !IGNORE_KEYS.contains(name.deref()) && !skip.contains(&name.deref()) {
            write(&val, pdf_dict.entry(pdf_writer::Name(name.deref()))?, ctx);
        }
    }
    Ok(())
}

pub(crate) fn stream_entries<D: Entries>(
    stream: &Stream<'_>,
    pdf_dict: &mut D,
    ctx: &mut ExtractionContext<'_>,
    skip: &[&[u8]],
) -> Result<(), D::Error> {
    let hayro_dict = stream.dict();
    let filters = stream.filter_entries();
    let mut skipped = STREAM_KEYS.to_vec();
    skipped.extend_from_slice(skip);
    if !filters.applied().any(|(f, _)| f == Filter::Crypt) {
        return write_dict(hayro_dict, pdf_dict, ctx, &skipped);
    }
    skipped.extend_from_slice(&[filters.key, FILTER, DECODE_PARMS, DP]);
    write_dict(hayro_dict, pdf_dict, ctx, &skipped)?;
    let kept = || {
        filters
            .entries()
            .filter(|e| e.filter != Some(Filter::Crypt))
    };
    if kept().next().is_none() {
        return Ok(());
    }
    let mut out = pdf_dict.entry(pdf_writer::Name(FILTER))?.array();
    for entry in kept() {
        write(&entry.written, out.push(), ctx);
    }
    out.finish();
    if let Some(params) = hayro_dict.get::<Array<'_>>(DP) {
        let mut out = pdf_dict.entry(pdf_writer::Name(DP))?.array();
        for (entry, param) in filters.entries().zip(params.written()) {
            if entry.filter != Some(Filter::Crypt) {
                write(&param, out.push(), ctx);
            }
        }
    }
    if kept().any(|e| e.params_written.is_some()) {
        let mut out = pdf_dict.entry(pdf_writer::Name(DECODE_PARMS))?.array();
        for entry in kept() {
            match &entry.params_written {
                Some(params) => write(params, out.push(), ctx),
                None => {
                    out.push().primitive(pdf_writer::Null);
                }
            }
        }
    }
    Ok(())
}
