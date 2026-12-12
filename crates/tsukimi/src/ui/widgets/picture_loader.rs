use std::{
    cell::{
        Cell,
        RefCell,
    },
    collections::VecDeque,
    sync::LazyLock,
    time::Duration,
};

use super::image_paintable::paintable_from_source_with_size;
use crate::{
    client::picture_source::PictureSource,
    ui::provider::tu_item::image_type::BACKDROP,
    utils::spawn,
};
use adw::{
    prelude::*,
    subclass::prelude::*,
};
use anyhow::Result;
use gtk::{
    CompositeTemplate,
    gdk,
    gio,
    glib,
};

const IMAGE_LOAD_DELAY: Duration = Duration::from_millis(80);
const MAX_APPLY_PER_TICK: usize = 4;
const APPLY_TICK_INTERVAL: Duration = Duration::from_millis(4);

static IMAGE_LOAD_SEMAPHORE: LazyLock<tokio::sync::Semaphore> = LazyLock::new(|| {
    tokio::sync::Semaphore::new(
        std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(4)
            .clamp(2, 4),
    )
});

struct PendingResult {
    loader: glib::WeakRef<PictureLoader>,
    load_token: LoadToken,
    paintable: Result<gdk::Paintable>,
}

thread_local! {
    static PENDING_RESULTS: RefCell<VecDeque<PendingResult>> = const { RefCell::new(VecDeque::new()) };
    static DRAIN_BUDGET: Cell<usize> = const { Cell::new(MAX_APPLY_PER_TICK) };
    static DRAIN_SCHEDULED: Cell<bool> = const { Cell::new(false) };
}

fn apply_pending_result(item: PendingResult) -> bool {
    let Some(obj) = item.loader.upgrade() else {
        return false;
    };
    if !item.load_token.is_current_for(&obj) {
        return false;
    }
    if let Some(binding) = obj.imp().binding.borrow_mut().as_mut() {
        binding.finish_request(item.paintable.is_ok());
    }
    match item.paintable {
        Ok(paintable) => obj.show_paintable(&paintable, &item.load_token),
        Err(_) if obj.imp().picture.paintable().is_none() => {
            obj.show_broken(&item.load_token);
        }
        Err(_) => {}
    }
    true
}

fn schedule_drain_timer() {
    DRAIN_SCHEDULED.with(|scheduled| {
        if scheduled.replace(true) {
            return;
        }
        glib::timeout_add_local_once(APPLY_TICK_INTERVAL, move || {
            DRAIN_SCHEDULED.with(|s| s.set(false));
            DRAIN_BUDGET.with(|b| b.set(MAX_APPLY_PER_TICK));
            drain_pending_results();
        });
    });
}

fn drain_pending_results() {
    let mut applied = 0usize;
    let budget = DRAIN_BUDGET.with(Cell::get);

    while applied < budget {
        let next = PENDING_RESULTS.with(|queue| queue.borrow_mut().pop_front());
        let Some(item) = next else {
            break;
        };
        if apply_pending_result(item) {
            applied += 1;
        }
    }

    DRAIN_BUDGET.with(|b| b.set(budget.saturating_sub(applied)));

    let has_more = PENDING_RESULTS.with(|queue| !queue.borrow().is_empty());
    if has_more || applied > 0 {
        schedule_drain_timer();
    }
}

fn enqueue_result(
    loader: glib::WeakRef<PictureLoader>, load_token: LoadToken, paintable: Result<gdk::Paintable>,
) {
    PENDING_RESULTS.with(|queue| {
        queue.borrow_mut().push_back(PendingResult {
            loader,
            load_token,
            paintable,
        });
    });

    if DRAIN_BUDGET.with(Cell::get) > 0 {
        drain_pending_results();
    } else {
        schedule_drain_timer();
    }
}

struct PictureBinding {
    source: PictureSource,
    logical_edge: Option<u32>,
    loaded_scale: i32,
    requested_scale: i32,
}

impl PictureBinding {
    fn new(source: PictureSource, size: Option<(i32, i32)>) -> Self {
        let logical_edge = Self::logical_edge(&source, size);
        Self {
            source,
            logical_edge,
            loaded_scale: 0,
            requested_scale: 0,
        }
    }

    fn logical_edge(source: &PictureSource, size: Option<(i32, i32)>) -> Option<u32> {
        match source {
            PictureSource::Item { image_type, .. } if *image_type != BACKDROP => {
                size.map(|(width, height)| width.max(height) as u32)
            }
            _ => None,
        }
    }

    fn matches(&self, source: &PictureSource, size: Option<(i32, i32)>) -> bool {
        self.source == *source && self.logical_edge == Self::logical_edge(source, size)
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
        pub active_source: RefCell<Option<PictureSource>>,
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

    pub fn reload_for_url(&self, url: &str) {
        self.reload_source(PictureSource::Url {
            url: url.to_string(),
        });
    }

    pub fn reload_source(&self, source: PictureSource) {
        self.set_source(source, None);
    }

    pub(crate) fn set_source(&self, source: PictureSource, size: Option<(i32, i32)>) {
        if self.imp().active_source.borrow().as_ref() == Some(&source)
            && self
                .imp()
                .binding
                .borrow()
                .as_ref()
                .is_some_and(|binding| binding.matches(&source, size))
        {
            return;
        }
        self.reset();
        self.imp().active_source.replace(Some(source.clone()));
        self.imp()
            .binding
            .replace(Some(PictureBinding::new(source, size)));
        self.ensure_loaded();
    }

    pub fn reset(&self) {
        let imp = self.imp();
        imp.active_source.replace(None);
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
            let delay = matches!(&source, PictureSource::Item { .. }).then_some(IMAGE_LOAD_DELAY);
            let paintable = paintable_from_source_with_size(
                source,
                delay,
                Some(load_token.cancellable.clone()),
                &IMAGE_LOAD_SEMAPHORE,
                max_dimension,
            )
            .await;
            enqueue_result(weak_self, load_token, paintable);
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
        imp.active_source.replace(None);
        imp.broken.set_visible(true);
        imp.spinner.set_visible(false);
    }

    /// Snaps the internal crossfade revealer immediately to 100% visible once a paintable
    /// is loaded, avoiding a double-fade flash when handing off from a hero transition.
    pub fn reveal_immediately(&self) {
        let imp = self.imp();
        if imp.picture.paintable().is_some() && !imp.revealer.is_child_revealed() {
            let prev = imp.revealer.transition_duration();
            imp.revealer.set_transition_duration(0);
            imp.revealer.set_reveal_child(false);
            imp.revealer.set_reveal_child(true);
            imp.revealer.set_transition_duration(prev);
        }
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
