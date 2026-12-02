use super::{Inheritable, Inheritance};
use crate::Pdf;
use crate::content::validate_operations;
use crate::evidence::{ReadEvidence, ReadIssue};
use crate::hash;
use crate::object::{MaybeRef, Name, Object, ObjectIdentifier};
use alloc::vec::Vec;

impl Pdf {
    /// Validates the non-image resource streams reachable from every page's inherited resources.
    pub fn check_text_resources(&self) -> Result<(), ReadEvidence> {
        self.read_text_resources().inspect_err(|event| {
            if let Some(evidence) = self.xref().evidence() {
                evidence.record(event.object, event.kind);
            }
        })
    }

    fn read_text_resources(&self) -> Result<(), ReadEvidence> {
        let mut inheritance = Inheritance::new(self);
        let mut seen = hash::Set::default();
        let mut containers = hash::Set::default();
        for page in self.pages().iter() {
            let resource =
                inheritance
                    .get(page, Inheritable::Resources)
                    .map_err(|_| ReadEvidence {
                        object: page.obj_id(),
                        kind: ReadIssue::PageTree,
                    })?;
            let Some(resource) = resource else { continue };
            let mut pending = Vec::from([(page.obj_id(), MaybeRef::NotRef(resource))]);
            while let Some((owner, item)) = pending.pop() {
                let (id, object) = match item {
                    MaybeRef::NotRef(obj) => (owner, obj),
                    MaybeRef::Ref(r) => {
                        let id = ObjectIdentifier::from(r);
                        if !seen.insert(id) {
                            continue;
                        }
                        let value = self.xref().get::<Object<'_>>(id).ok_or(ReadEvidence {
                            object: Some(id),
                            kind: ReadIssue::MissingObject,
                        })?;
                        (Some(id), value)
                    }
                };
                let issue = |kind| ReadEvidence { object: id, kind };
                let dict = match object {
                    Object::Stream(stream) => {
                        let dict = stream.dict();
                        match dict.get::<Name<'_>>(b"Subtype").as_deref() {
                            Some(b"Image") => continue,
                            Some(b"Form") => {
                                let data = stream
                                    .decoded_strict()
                                    .map_err(|_| issue(ReadIssue::PageContent))?;
                                validate_operations(&data)
                                    .map_err(|offset| issue(ReadIssue::Operation(offset)))?;
                            }
                            _ => stream
                                .drain_strict(&mut |_| {})
                                .map_err(|_| issue(ReadIssue::PageContent))?,
                        }
                        dict.clone()
                    }
                    Object::Array(array) => {
                        if !containers.insert(array.content_key()) {
                            continue;
                        }
                        pending.extend(array.raw_iter().map(|value| (id, value)));
                        continue;
                    }
                    Object::Dict(dict) => dict,
                    _ => continue,
                };
                if !containers.insert(dict.content_key()) {
                    continue;
                }
                for key in dict.keys() {
                    let child = dict
                        .get_raw::<Object<'_>>(key)
                        .ok_or_else(|| issue(ReadIssue::PageContent))?;
                    pending.push((id, child));
                }
            }
        }
        Ok(())
    }
}
