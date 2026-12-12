use std::sync::LazyLock;

use super::image_paintable::paintable_from_file;
use crate::{
    client::picture_source::PictureSource,
    ui::provider::tu_item::image_type::BACKDROP,
    utils::{
        resolve_picture_file_with_size,
        spawn,
    },
};
use adw::{
    prelude::*,
    subclass::prelude::*,
};
use anyhow::{
    Result,
    bail,
};
use gtk::{
    CompositeTemplate,
    gdk,
    gio,
    glib,
};

const IMAGE_LOAD_DELAY: std::time::Duration = std::time::Duration::from_millis(80);
static IMAGE_LOAD_SEMAPHORE: LazyLock<tokio::sync::Semaphore> = LazyLock::new(|| {
    tokio::sync::Semaphore::new(
        std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(4),
    )
});

struct PictureBinding {
    source: PictureSource,
    logical_edge: Option<u32>,
    loaded_scale: i32,
    requested_scale: i32,
}

impl PictureBinding {
    fn new(source: PictureSource, size: Option<(i32, i32)>) -> Self {
        let logical_edge = match &source {
            PictureSource::Item { image_type, .. } if *image_type != BACKDROP => {
                size.map(|(width, height)| width.max(height) as u32)
            }
            _ => None,
        };
        Self {
            source,
            logical_edge,
            loaded_scale: 0,
            requested_scale: 0,
        }
    }

    fn request(&mut self, scale: i32) -> Option<(PictureSource, Option<u32>)> {
        let scale = if self.logical_edge.is_some() {
            scale
        } else {
            1
        };
        // Reuse the sharper image when moving to a lower-density monitor.
        if scale <= self.requested_scale {
            return None;
        }
        self.requested_scale = scale;
        // Nearby card sizes can share one cached image, e.g. 550 and 572 both use 600.
        let max_dimension = self
            .logical_edge
            .map(|edge| (edge * scale as u32).next_multiple_of(100));
        Some((self.source.clone(), max_dimension))
    }

    fn finish_request(&mut self, success: bool) {
        if success {
            self.loaded_scale = self.requested_scale;
        } else {
            self.requested_scale = self.loaded_scale;
        }
    }
}

#[derive(Clone)]
struct LoadToken {
    cancellable: gio::Cancellable,
    generation: u64,
}

impl LoadToken {
    fn is_cancelled(&self) -> bool {
        self.cancellable.is_cancelled()
    }

    fn is_current_for(&self, loader: &PictureLoader) -> bool {
        !self.is_cancelled() && loader.imp().generation.get() == self.generation
    }
}

pub mod imp {
    use std::cell::{
        Cell,
        RefCell,
    };

    use glib::subclass::InitializingObject;

    use super::*;

    #[derive(CompositeTemplate, Default)]
    #[template(resource = "/moe/tsuna/tsukimi/ui/picture_loader.ui")]
    pub struct PictureLoader {
        pub(super) binding: RefCell<Option<PictureBinding>>,
        #[template_child]
        pub revealer: TemplateChild<gtk::Revealer>,
        #[template_child]
        pub picture: TemplateChild<gtk::Picture>,
        #[template_child]
        pub spinner: TemplateChild<adw::Spinner>,
        #[template_child]
        pub broken: TemplateChild<gtk::Box>,
        pub cancellable: RefCell<Option<gio::Cancellable>>,
        pub generation: Cell<u64>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PictureLoader {
        const NAME: &'static str = "PictureLoader";
        type Type = super::PictureLoader;
        type ParentType = adw::Bin;

        fn class_init(klass: &mut Self::Class) {
            klass.bind_template();
        }

        fn instance_init(obj: &InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for PictureLoader {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj()
                .connect_scale_factor_notify(|obj| obj.ensure_loaded());
        }

        fn dispose(&self) {
            self.obj().cancel_current_request();
        }
    }

    impl WidgetImpl for PictureLoader {
        fn map(&self) {
            self.parent_map();
            self.obj().ensure_loaded();
        }
    }
    impl BinImpl for PictureLoader {}
}

glib::wrapper! {
    pub struct PictureLoader(ObjectSubclass<imp::PictureLoader>)
        @extends gtk::Widget, adw::Bin, @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl PictureLoader {
    pub fn new_for_url(url: &str) -> Self {
        Self::new_for_source(PictureSource::Url {
            url: url.to_string(),
        })
    }

    pub(crate) fn new_for_source(source: PictureSource) -> Self {
        let obj = glib::Object::new::<Self>();
        obj.set_source(source, None);
        obj
    }

    pub(crate) fn set_source(&self, source: PictureSource, size: Option<(i32, i32)>) {
        self.reset();
        self.imp()
            .binding
            .replace(Some(PictureBinding::new(source, size)));
        self.ensure_loaded();
    }

    pub fn reset(&self) {
        let imp = self.imp();
        imp.binding.take();
        self.cancel_current_request();
        imp.revealer.set_reveal_child(false);
        imp.broken.set_visible(false);
        imp.spinner.set_visible(true);
        imp.picture.set_paintable(None::<&gdk::Paintable>);
    }

    pub fn reset_in(widget: &gtk::Widget) {
        if let Some(picture_loader) = widget.downcast_ref::<Self>() {
            picture_loader.reset();
            return;
        }

        if let Some(bin) = widget.downcast_ref::<adw::Bin>()
            && let Some(child) = bin.child()
        {
            Self::reset_in(&child);
        }
    }

    fn ensure_loaded(&self) {
        // Recycled cards can be bound before they belong to a window with a known scale.
        if !self.is_mapped() {
            return;
        }
        let Some((source, max_dimension)) = self
            .imp()
            .binding
            .borrow_mut()
            .as_mut()
            .and_then(|binding| binding.request(self.scale_factor()))
        else {
            return;
        };
        let load_token = self.new_request();
        let weak_self = self.downgrade();
        spawn(async move {
            let paintable = Self::load_paintable(load_token.clone(), source, max_dimension).await;
            let Some(obj) = weak_self.upgrade() else {
                return;
            };
            if !load_token.is_current_for(&obj) {
                return;
            }
            if let Some(binding) = obj.imp().binding.borrow_mut().as_mut() {
                binding.finish_request(paintable.is_ok());
            }
            if let Ok(paintable) = paintable {
                obj.show_paintable(&paintable, &load_token);
            } else if obj.imp().picture.paintable().is_none() {
                obj.show_broken(&load_token);
            }
        });
    }

    fn new_request(&self) -> LoadToken {
        let generation = self.cancel_current_request();
        let cancellable = gio::Cancellable::new();
        self.imp().cancellable.replace(Some(cancellable.clone()));
        LoadToken {
            cancellable,
            generation,
        }
    }

    fn cancel_current_request(&self) -> u64 {
        if let Some(cancellable) = self.imp().cancellable.borrow_mut().take() {
            cancellable.cancel();
        }
        let generation = self.imp().generation.get().wrapping_add(1);
        self.imp().generation.set(generation);
        generation
    }

    async fn load_paintable(
        load_token: LoadToken, source: PictureSource, max_dimension: Option<u32>,
    ) -> Result<gdk::Paintable> {
        if load_token.is_cancelled() {
            bail!("image load cancelled");
        }

        if matches!(&source, PictureSource::Item { .. }) {
            glib::timeout_future(IMAGE_LOAD_DELAY).await;
            if load_token.is_cancelled() {
                bail!("image load cancelled");
            }
        }

        let file = resolve_picture_file_with_size(source, max_dimension).await?;
        if load_token.is_cancelled() {
            bail!("image load cancelled");
        }
        Self::load_file(file, &load_token).await
    }

    async fn load_file(file: gio::File, load_token: &LoadToken) -> Result<gdk::Paintable> {
        let _permit = IMAGE_LOAD_SEMAPHORE.acquire().await?;
        paintable_from_file(file, Some(load_token.cancellable.clone())).await
    }

    fn show_paintable(&self, paintable: &gdk::Paintable, load_token: &LoadToken) {
        if !load_token.is_current_for(self) {
            return;
        }
        let imp = self.imp();
        imp.picture.set_paintable(Some(paintable));
        imp.broken.set_visible(false);
        imp.spinner.set_visible(false);
        imp.revealer.set_reveal_child(true);
    }

    fn show_broken(&self, load_token: &LoadToken) {
        if !load_token.is_current_for(self) {
            return;
        }
        let imp = self.imp();
        imp.broken.set_visible(true);
        imp.spinner.set_visible(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{
        provider::tu_item::image_type::{
            BANNER,
            PRIMARY,
            THUMB,
        },
        widgets::tu_item::CardShape,
    };

    fn cover(image_type: &'static str, shape: CardShape) -> PictureBinding {
        let source = PictureSource::Item {
            id: "item".into(),
            tag: "tag".into(),
            image_type,
            image_index: None,
        };
        PictureBinding::new(source, Some(shape.size()))
    }

    #[test]
    fn covers_use_the_scaled_long_edge_of_the_card() {
        for (image_type, shape, expected) in [
            (PRIMARY, CardShape::Portrait, 600),
            (PRIMARY, CardShape::Backdrop, 600),
            (THUMB, CardShape::Backdrop, 600),
            (PRIMARY, CardShape::Square, 500),
            (BANNER, CardShape::Banner, 900),
        ] {
            let mut binding = cover(image_type, shape);
            assert_eq!(binding.request(2).unwrap().1, Some(expected));
        }
    }

    #[test]
    fn failed_upgrades_can_be_retried_without_reloading_the_visible_image() {
        let mut poster = cover(PRIMARY, CardShape::Portrait);
        assert!(poster.request(1).is_some());
        poster.finish_request(true);
        assert!(poster.request(2).is_some());
        poster.finish_request(false);
        assert!(poster.request(1).is_none());
        assert!(poster.request(2).is_some());
    }

    #[test]
    fn remapping_and_moving_between_displays_only_requests_upgrades() {
        let mut poster = cover(PRIMARY, CardShape::Portrait);
        assert_eq!(poster.request(1).unwrap().1, Some(300));
        assert!(poster.request(1).is_none());
        assert_eq!(poster.request(2).unwrap().1, Some(600));
        assert!(poster.request(1).is_none());
        assert!(poster.request(2).is_none());

        let mut backdrop = cover(BACKDROP, CardShape::Backdrop);
        assert_eq!(backdrop.request(1).unwrap().1, None);
        assert!(backdrop.request(2).is_none());
    }
}
