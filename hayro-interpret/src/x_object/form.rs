use crate::context::Context;
use crate::device::Device;
use crate::{ClipPath, FillRule, interpret};
use hayro_syntax::content::TypedIter;
use hayro_syntax::object::Dict;
use hayro_syntax::object::Stream;
use hayro_syntax::object::dict::keys::*;
use hayro_syntax::page::Resources;
use kurbo::{Affine, Rect, Shape};
use std::borrow::Cow;

pub(crate) struct FormXObject<'a> {
    pub(crate) decoded: Cow<'a, [u8]>,
    pub(crate) matrix: Affine,
    pub(crate) bbox: [f64; 4],
    is_transparency_group: bool,
    isolated: bool,
    knockout: bool,
    pub(crate) dict: Dict<'a>,
    pub(crate) resources: Option<Resources<'a>>,
}

impl<'a> FormXObject<'a> {
    pub(crate) fn new(stream: &Stream<'a>) -> Option<Self> {
        let (bbox, matrix) = crate::geometry::box_and_matrix(stream.dict())?;
        Self::with_geometry(stream, bbox, matrix)
    }

    pub(crate) fn with_geometry(
        stream: &Stream<'a>,
        bbox: [f64; 4],
        matrix: Affine,
    ) -> Option<Self> {
        let dict = stream.dict();

        let mut decoded = if let Some(evidence) = dict.xref().evidence() {
            use hayro_syntax::evidence::ReadIssue;
            let data = stream
                .decoded_strict()
                .map_err(|_| evidence.record(dict.obj_id(), ReadIssue::PageContent))
                .ok()?;
            hayro_syntax::content::validate_operations(&data)
                .map_err(|offset| evidence.record(dict.obj_id(), ReadIssue::Operation(offset)))
                .ok()?;
            data
        } else {
            stream.decoded_data().ok()?
        };
        if let Cow::Owned(bytes) = &mut decoded {
            bytes.shrink_to_fit();
        }
        let resources = dict.get(RESOURCES).map(Resources::new);

        let group = dict.get::<Dict<'_>>(GROUP);
        let flag = |key| {
            group
                .as_ref()
                .and_then(|g| g.get::<bool>(key))
                .unwrap_or(false)
        };

        Some(Self {
            decoded,
            matrix,
            is_transparency_group: group.is_some(),
            isolated: flag(I),
            knockout: flag(K),
            bbox,
            dict: dict.clone(),
            resources,
        })
    }

    pub(crate) fn draw(
        &self,
        resources: &Resources<'a>,
        context: &mut Context<'a>,
        device: &mut impl Device<'a>,
    ) {
        if context.ocg_state.is_visible() && context.ocg_state.shows(context.xref, &self.dict) {
            self.draw_content(resources, context, device);
        }
    }

    pub(crate) fn draw_content(
        &self,
        resources: &Resources<'a>,
        context: &mut Context<'a>,
        device: &mut impl Device<'a>,
    ) {
        if !context.ocg_state.is_visible() {
            return;
        }
        if !context.begin_nested_interpretation() {
            if let Some(evidence) = self.dict.xref().evidence() {
                evidence.record(
                    self.dict.obj_id(),
                    hayro_syntax::evidence::ReadIssue::MissingXObject,
                );
            }
            return;
        }

        let iter = TypedIter::new(self.decoded.as_ref());

        context.path_mut().truncate(0);
        context.save_state();
        context.pre_concat_affine(self.matrix);
        context.push_root_transform();

        if self.is_transparency_group {
            device.push_transparency_group(
                context.fill_paint().alpha,
                std::mem::take(&mut context.compositing_mut().soft_mask),
                std::mem::take(&mut context.compositing_mut().blend_mode),
                self.isolated,
                self.knockout,
            );

            context.fill_paint_mut().alpha = 1.0;
            context.stroke_paint_mut().alpha = 1.0;
        }

        device.push_clip_path(&ClipPath {
            path: context.ctm()
                * Rect::new(self.bbox[0], self.bbox[1], self.bbox[2], self.bbox[3]).to_path(0.1),
            fill: FillRule::NonZero,
        });

        let parent = std::mem::replace(&mut context.content_owner, self.dict.obj_id());
        interpret(
            iter,
            self.resources.as_ref().unwrap_or(resources),
            context,
            device,
        );

        context.content_owner = parent;
        device.pop_clip();

        if self.is_transparency_group {
            device.pop_transparency_group();
        }

        context.pop_root_transform();
        context.restore_state(device);

        context.end_nested_interpretation();
    }
}
