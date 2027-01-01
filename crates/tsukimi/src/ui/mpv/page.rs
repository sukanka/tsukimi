use std::sync::Arc;

use adw::prelude::*;
use dandanapi_client::SearchSearchEpisodesParams;
use gettextrs::gettext;
use glib::Object;
use gtk::{
    Builder,
    GestureClick,
    PopoverMenu,
    gdk::{
        self,
        Rectangle,
    },
    gio,
    glib::{
        self,
        translate::IntoGlib,
    },
    subclass::prelude::*,
};
use itertools::Itertools;
use mutsumi::*;
use url::Url;

use super::{
    DanmakuPopoverStatus,
    danmaku_cache_map::DanmakuCacheMap,
    danmaku_client::DanmakuClient,
    sink::MPVPlaySink,
};
use crate::{
    client::{
        error::UserFacingError,
        jellyfin_client::{
            BackType,
            JELLYFIN_CLIENT,
            Session,
        },
        structs::{
            Back,
            MediaSegmentType,
            MediaSource,
            MediaStream,
        },
    },
    close_on_error,
    ui::{
        GlobalToast,
        models::SETTINGS,
        provider::tu_item::{
            TuItem,
            item_type::{
                EPISODE,
                MOVIE,
            },
        },
        widgets::{
            check_row::CheckRow,
            item::SelectedVideoSubInfo,
            item_utils::{
                make_subtitle_version_choice,
                make_video_version_choice_from_matcher,
            },
            song_widget::format_duration,
            window::Window,
        },
    },
    utils::{
        spawn,
        spawn_g_timeout,
        spawn_tokio,
        spawn_tokio_blocking,
    },
};

const MIN_MOTION_TIME: i64 = 100000;
const PREV_CHAPTER_KEY: gtk::gdk::Key = gtk::gdk::Key::Page_Down;
const NEXT_CHAPTER_KEY: gtk::gdk::Key = gtk::gdk::Key::Page_Up;
const MAX_EXTERNAL_DANMAKU_BYTES: usize = 16 * 1024 * 1024;

async fn fetch_danmaku_track(uri: &str) -> anyhow::Result<Vec<Danmaku>> {
    let stream = gio::File::for_uri(uri)
        .read_future(glib::Priority::DEFAULT)
        .await?;
    let mut bytes = Vec::new();
    loop {
        let chunk = stream
            .read_bytes_future(64 * 1024, glib::Priority::DEFAULT)
            .await?;
        if chunk.is_empty() {
            break;
        }
        if bytes.len() + chunk.len() > MAX_EXTERNAL_DANMAKU_BYTES {
            let _ = stream.close_future(glib::Priority::DEFAULT).await;
            anyhow::bail!("External danmaku track exceeds the 16 MiB limit");
        }
        bytes.extend_from_slice(chunk.as_ref());
    }
    stream.close_future(glib::Priority::DEFAULT).await?;

    spawn_tokio_blocking(move || -> anyhow::Result<_> {
        let mut danmaku = parse_bilibili_xml(std::str::from_utf8(&bytes)?)?;
        danmaku
            .retain(|item| !item.content.is_empty() && item.start.is_finite() && item.start >= 0.0);
        Ok(danmaku)
    })
    .await
}

struct ExternalDanmaku {
    uri: String,
    // Keep the observed URI after fallback or a manual override to deduplicate track updates.
    preferred: bool,
}

fn danmaku_timeline(items: &[Danmaku]) -> Vec<f64> {
    items
        .iter()
        .filter(|item| item.start.is_finite() && item.start >= 0.0)
        .map(|item| item.start / 1000.0)
        .collect()
}

#[derive(PartialEq, Eq)]
struct PlaybackCacheKey {
    account_name: String,
    user_id: String,
    endpoint: Option<Url>,
    item_id: String,
    media_source_id: Option<String>,
    video_index: Option<i64>,
    subtitle_index: Option<i64>,
    subtitle_language: String,
    video_matcher: Option<String>,
}

impl PlaybackCacheKey {
    fn matches_session(&self, session: &Session) -> bool {
        self.account_name == session.account.servername
            && self.user_id == session.account.user_id
            && self.endpoint.as_ref() == session.url_headers.as_ref().map(|(url, _)| url)
    }
}

#[derive(Clone)]
pub(super) struct DanmakuRequest {
    pub(super) generation: u64,
    pub(super) item: TuItem,
    pub(super) session: Arc<Session>,
}

#[derive(Clone, Copy)]
enum MpvLoad {
    Issued(u64),
    Started(u64),
}

#[derive(Clone, Copy)]
enum MpvTrackKind {
    Audio,
    Subtitle,
}

impl MpvTrackKind {
    fn track_kind(self) -> TrackKind {
        match self {
            Self::Audio => TrackKind::Audio,
            Self::Subtitle => TrackKind::Subtitle,
        }
    }

    fn property(self) -> &'static str {
        match self {
            Self::Audio => "aid",
            Self::Subtitle => "sid",
        }
    }
}

enum MediaSourceFallback {
    DirectPlay(String),
    PlaybackInfo,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ClickState {
    #[default]
    Idle,
    Pressed,
    PressedAfterStop,
    SinglePending,
}

mod imp {

    use std::cell::{
        Cell,
        RefCell,
    };

    use gettextrs::gettext;
    use glib::subclass::InitializingObject;
    use gtk::{
        CompositeTemplate,
        PopoverMenu,
        glib,
    };

    #[cfg(target_os = "linux")]
    use mpris_server::LocalServer;
    #[cfg(target_os = "linux")]
    use once_cell::sync::OnceCell;

    use super::MediaSourceFallback;

    use crate::{
        APP_ID,
        client::structs::{
            Back,
            MediaSegment,
        },
        ui::{
            models::SETTINGS,
            mpv::{
                DanmakuPopover,
                VolumeBar,
                danmaku_sync::DanmakuSync,
                menu_actions::MenuActions,
                sink::MPVPlaySink,
                trickplay::TrickplayController,
            },
            provider::tu_item::TuItem,
        },
    };

    use super::*;

    #[derive(CompositeTemplate, Default, glib::Properties)]
    #[template(resource = "/moe/tsuna/tsukimi/ui/mpvpage.ui")]
    #[properties(wrapper_type = super::MPVPage)]
    pub struct MPVPage {
        #[property(get, set, nullable)]
        pub url: RefCell<Option<String>>,
        #[property(get, set = Self::set_fullscreened, explicit_notify)]
        pub fullscreened: Cell<bool>,
        #[property(get, set = Self::set_paused)]
        pub paused: Cell<bool>,
        #[template_child]
        pub video: TemplateChild<MPVPlaySink>,
        #[template_child]
        pub danmakw: TemplateChild<mutsumi::Danmakw>,
        #[template_child]
        pub danmaku_popover_content: TemplateChild<DanmakuPopover>,
        #[template_child]
        pub bottom_revealer: TemplateChild<gtk::Revealer>,
        #[template_child]
        pub top_revealer: TemplateChild<gtk::Revealer>,
        #[template_child]
        pub play_pause_image: TemplateChild<gtk::Image>,
        #[template_child]
        pub video_scale: TemplateChild<MutsumiVideoScale>,
        #[template_child]
        pub progress_time_label: TemplateChild<gtk::Label>,
        #[template_child]
        pub duration_label: TemplateChild<gtk::Label>,
        #[template_child]
        pub spinner: TemplateChild<adw::Spinner>,
        #[template_child]
        pub loading_box: TemplateChild<gtk::Box>,
        #[template_child]
        pub skip_segment_revealer: TemplateChild<gtk::Revealer>,
        #[template_child]
        pub skip_segment_button: TemplateChild<gtk::Button>,
        #[template_child]
        pub network_speed_label: TemplateChild<gtk::Label>,
        #[template_child]
        pub network_speed_label_2: TemplateChild<gtk::Button>,
        #[template_child]
        pub playback_speed_indicator: TemplateChild<gtk::Button>,
        #[template_child]
        pub playback_speed_button_content: TemplateChild<adw::ButtonContent>,
        #[template_child]
        pub audio_tracks_menu_button: TemplateChild<gtk::MenuButton>,
        #[template_child]
        pub subtitle_tracks_menu_button: TemplateChild<gtk::MenuButton>,
        #[template_child]
        pub title_label1: TemplateChild<gtk::Label>,
        #[template_child]
        pub title_label2: TemplateChild<gtk::Label>,
        #[template_child]
        pub sub_listbox: TemplateChild<gtk::ListBox>,
        #[template_child]
        pub audio_listbox: TemplateChild<gtk::ListBox>,
        pub timeout: RefCell<Option<glib::source::SourceId>>,
        pub back_timeout: RefCell<Option<glib::source::SourceId>>,
        pub back: RefCell<Option<Back>>,
        pub seeking: Cell<bool>,
        pub(super) danmaku_sync: DanmakuSync,
        pub last_playback_position: Cell<f64>,
        pub x: Cell<f64>,
        pub y: Cell<f64>,
        pub last_motion_time: Cell<i64>,
        pub suburl: RefCell<Option<String>>,
        pub(super) media_source_fallback: RefCell<Option<MediaSourceFallback>>,
        pub skippable_segments: RefCell<Option<Vec<MediaSegment>>>,
        pub current_segment_end: Cell<Option<f64>>,
        pub trickplay: TrickplayController,
        pub popover: RefCell<Option<PopoverMenu>>,
        pub popover_count: Cell<u32>,
        pub menu_actions: MenuActions,

        #[cfg(target_os = "linux")]
        pub mpris_server: OnceCell<LocalServer<super::MPVPage>>,

        #[cfg(target_os = "linux")]
        pub mpris_art_url: RefCell<Option<String>>,

        #[template_child]
        pub playback_speed_adj: TemplateChild<gtk::Adjustment>,

        #[template_child]
        pub volume_adj: TemplateChild<gtk::Adjustment>,

        #[template_child]
        pub volume_button: TemplateChild<gtk::MenuButton>,

        #[template_child]
        pub volume_bar: TemplateChild<VolumeBar>,

        #[property(get, set, nullable)]
        pub current_video: RefCell<Option<TuItem>>,
        pub current_episode_list: RefCell<Vec<TuItem>>,

        #[property(get, set, default_value = true)]
        pub key_vaild: Cell<bool>,

        pub video_version_matcher: RefCell<Option<String>>,
        pub last_nonzero_volume: Cell<f64>,
        pub danmaku_count: Cell<usize>,
        pub danmaku_generation: Cell<u64>,
        pub(super) external_danmaku: RefCell<Option<ExternalDanmaku>>,
        // A parked file is still loaded, but its generation is no longer current.
        pub file_loaded: Cell<bool>,
        pub(super) playback_key: RefCell<Option<PlaybackCacheKey>>,
        pub(super) play_generation: Cell<u64>,
        pub(super) mpv_load: Cell<Option<MpvLoad>>,
        pub(super) pending_url: RefCell<Option<String>>,

        pub click_state: Cell<ClickState>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for MPVPage {
        const NAME: &'static str = "MPVPage";
        type Type = super::MPVPage;
        type ParentType = adw::NavigationPage;

        fn class_init(klass: &mut Self::Class) {
            MutsumiVideoScale::ensure_type();
            klass.bind_template();
            klass.bind_template_instance_callbacks();
            klass.install_action("mpv.play-pause", None, move |mpv, _action, _parameter| {
                mpv.on_play_pause_clicked();
            });
            klass.install_action("mpv.show-info", None, move |mpv, _action, _parameter| {
                mpv.on_info_clicked();
            });
            klass.install_action("mpv.backward", None, move |mpv, _action, _parameter| {
                mpv.on_backward();
            });
            klass.install_action("mpv.forward", None, move |mpv, _action, _parameter| {
                mpv.on_forward();
            });
            klass.install_action("mpv.chapter-prev", None, move |mpv, _action, _parameter| {
                mpv.chapter_prev();
            });
            klass.install_action("mpv.chapter-next", None, move |mpv, _action, _parameter| {
                mpv.chapter_next();
            });
            klass.install_action(
                "mpv.show-settings",
                None,
                move |mpv, _action, _parameter| {
                    mpv.on_sidebar_clicked();
                },
            );
            klass.install_action(
                "mpv.show-playlist",
                None,
                move |mpv, _action, _parameter| {
                    mpv.on_playlist_clicked();
                },
            );
            klass.install_action_async(
                "mpv.next-video",
                None,
                |mpv, _action, _parameter| async move {
                    mpv.on_next_video().await;
                },
            );
            klass.install_action_async(
                "mpv.previous-video",
                None,
                move |mpv, _action, _parameter| async move {
                    mpv.on_previous_video().await;
                },
            );
        }

        fn instance_init(obj: &InitializingObject<Self>) {
            obj.init_template();
        }
    }

    #[glib::derived_properties]
    impl ObjectImpl for MPVPage {
        fn constructed(&self) {
            self.parent_constructed();

            SETTINGS
                .bind(
                    "mpv-show-buffer-speed",
                    &self.network_speed_label_2.get(),
                    "visible",
                )
                .build();

            SETTINGS
                .bind("mpv-default-volume", &self.volume_adj.get(), "value")
                .flags(gtk::gio::SettingsBindFlags::SET)
                .build();

            self.video_scale.set_player(Some(self.video.player()));

            let obj = self.obj();

            self.video_scale.connect_hover_time_changed(glib::clone!(
                #[weak]
                obj,
                move |scale, time| {
                    obj.imp().trickplay.request_preview(time, scale);
                }
            ));

            self.video_scale.connect_seek_finished(glib::clone!(
                #[weak]
                obj,
                move |_, value| {
                    obj.imp().video.update_position(value);
                }
            ));

            self.danmaku_popover_content.set_page(&obj);
            obj.set_popover();

            obj.connect_root_notify(|obj| {
                if let Some(window) = obj.root().and_downcast::<gtk::Window>() {
                    window
                        .bind_property("fullscreened", obj, "fullscreened")
                        .sync_create()
                        .build();
                }
            });

            obj.listen_events();

            // Initialize MPRIS server

            glib::spawn_future_local(glib::clone!(
                #[weak(rename_to = imp)]
                self,
                async move {
                    let app_id = format!("{}.{}", APP_ID, "mpv");
                    if let Err(e) = imp.obj().initialize_mpris(&app_id).await {
                        tracing::warn!("Failed to initialize mpris server: {}", e);
                    }
                }
            ));
        }
    }

    impl WidgetImpl for MPVPage {}

    impl WindowImpl for MPVPage {}

    impl ApplicationWindowImpl for MPVPage {}

    impl adw::subclass::navigation_page::NavigationPageImpl for MPVPage {}

    impl MPVPage {
        fn set_fullscreened(&self, fullscreened: bool) {
            if fullscreened == self.fullscreened.get() {
                return;
            }

            self.fullscreened.set(fullscreened);

            self.obj().notify_fullscreened();
        }

        fn set_paused(&self, paused: bool) {
            let play_pause_image = self.play_pause_image.get();
            let menu_actions_play_pause_button = self.menu_actions.imp().play_pause_button.get();
            if paused {
                play_pause_image.set_icon_name(Some("media-playback-start-symbolic"));
                play_pause_image.set_tooltip_text(Some(&gettext("Play")));
                menu_actions_play_pause_button.set_icon_name("media-playback-start-symbolic");
                menu_actions_play_pause_button.set_tooltip_text(Some(&gettext("Play")));
            } else {
                play_pause_image.set_icon_name(Some("media-playback-pause-symbolic"));
                play_pause_image.set_tooltip_text(Some(&gettext("Pause")));
                menu_actions_play_pause_button.set_icon_name("media-playback-pause-symbolic");
                menu_actions_play_pause_button.set_tooltip_text(Some(&gettext("Pause")));
            }
            self.paused.set(paused);

            if self.obj().playback_ready()
                && !self.loading_box.is_visible()
                && !self.danmaku_sync.is_pending()
                && self.danmaku_popover_content.enabled()
            {
                self.danmakw.set_paused(paused);
            }
        }
    }
}

glib::wrapper! {
    pub struct MPVPage(ObjectSubclass<imp::MPVPage>)
        @extends gtk::ApplicationWindow, gtk::Window, gtk::Widget ,adw::NavigationPage,
        @implements gio::ActionGroup, gio::ActionMap, gtk::Accessible, gtk::Buildable,
                    gtk::ConstraintTarget, gtk::Native, gtk::Root, gtk::ShortcutManager;
}

impl Default for MPVPage {
    fn default() -> Self {
        Self::new()
    }
}

#[gtk::template_callbacks]
impl MPVPage {
    pub fn new() -> Self {
        Object::new()
    }

    pub(super) fn next_danmaku_generation(&self) -> u64 {
        let generation = self.imp().danmaku_generation.get().wrapping_add(1);
        self.imp().danmaku_generation.set(generation);
        generation
    }

    pub(super) fn danmaku_request(&self) -> Option<DanmakuRequest> {
        let imp = self.imp();
        let item = self.current_video()?;
        let session = JELLYFIN_CLIENT.session.load_full();
        imp.playback_key
            .borrow()
            .as_ref()
            .is_some_and(|key| key.matches_session(&session))
            .then(|| DanmakuRequest {
                generation: imp.danmaku_generation.get(),
                item,
                session,
            })
    }

    pub(super) fn is_current_danmaku_request(&self, request: &DanmakuRequest) -> bool {
        self.imp().danmaku_generation.get() == request.generation
            && self.current_video().as_ref() == Some(&request.item)
            && Arc::ptr_eq(&request.session, &JELLYFIN_CLIENT.session())
    }

    pub(super) fn external_danmaku_source(&self) -> Option<String> {
        self.imp()
            .external_danmaku
            .borrow()
            .as_ref()
            .filter(|track| track.preferred)
            .map(|track| track.uri.clone())
    }

    fn load_external_danmaku_track(&self, track: Option<DanmakuTrack>) {
        let imp = self.imp();
        let uri = track.map(|track| track.external_url);
        if imp
            .external_danmaku
            .borrow()
            .as_ref()
            .map(|track| track.uri.as_str())
            == uri.as_deref()
        {
            return;
        }

        let removed = uri.is_none();
        let previous = imp.external_danmaku.replace(uri.map(|uri| ExternalDanmaku {
            uri,
            preferred: true,
        }));
        if removed && previous.is_some_and(|track| !track.preferred) {
            return;
        }
        self.refresh_danmaku_source(imp.danmaku_popover_content.enabled());
    }

    pub(super) fn on_danmaku_source_changed(&self) {
        if self.external_danmaku_source().is_some() && self.has_danmaku() {
            // Keep the loaded XML track while invalidating pending online requests.
            self.next_danmaku_generation();
        } else if self.current_video().is_some() {
            self.refresh_danmaku_source(self.imp().danmaku_popover_content.enabled());
        } else {
            self.next_danmaku_generation();
            self.clear_danmaku(DanmakuPopoverStatus::Idle);
        }
    }

    fn refresh_danmaku_source(&self, enabled: bool) {
        let Some(mut request) = self.danmaku_request() else {
            return;
        };
        request.generation = self.next_danmaku_generation();
        let status = if let Some(uri) = self.external_danmaku_source() {
            if enabled {
                self.load_external_danmaku(uri, request);
                return;
            }
            DanmakuPopoverStatus::Idle
        } else if let Some(client) = DanmakuClient::instance() {
            if enabled {
                self.auto_search_danmaku(client, request);
                return;
            }
            DanmakuPopoverStatus::Idle
        } else {
            DanmakuPopoverStatus::SecretNotExist
        };
        self.clear_danmaku(status);
    }

    fn load_external_danmaku(&self, uri: String, request: DanmakuRequest) {
        self.clear_danmaku(DanmakuPopoverStatus::Loading);
        spawn(glib::clone!(
            #[weak(rename_to = obj)]
            self,
            async move {
                if !obj.is_current_danmaku_request(&request) {
                    return;
                }
                let result = fetch_danmaku_track(&uri).await;
                if !obj.is_current_danmaku_request(&request) {
                    return;
                }
                match result {
                    Ok(danmaku) if !danmaku.is_empty() => {
                        let status = DanmakuPopoverStatus::ExternalLoaded(
                            danmaku.len(),
                            gettext("External danmaku track"),
                        );
                        obj.apply_danmaku(danmaku, status);
                    }
                    _ => {
                        tracing::warn!("External danmaku track failed to load or was empty");
                        obj.fallback_from_external_danmaku();
                    }
                }
            }
        ));
    }

    fn fallback_from_external_danmaku(&self) {
        let imp = self.imp();
        if let Some(track) = imp.external_danmaku.borrow_mut().as_mut() {
            track.preferred = false;
        }
        self.refresh_danmaku_source(imp.danmaku_popover_content.enabled());
    }

    fn danmaku_search_title(item: &TuItem) -> String {
        item.season_name()
            .filter(|name| !name.trim().is_empty())
            .or_else(|| item.series_name().filter(|name| !name.trim().is_empty()))
            .unwrap_or_else(|| item.name())
    }

    fn auto_search_danmaku(&self, client: DanmakuClient, request: DanmakuRequest) {
        let item = &request.item;
        if let Some(cached) =
            DanmakuCacheMap::load().cached_danmaku(item, &request.session, &client)
        {
            self.clear_danmaku(DanmakuPopoverStatus::Loading);
            spawn_g_timeout(glib::clone!(
                #[weak(rename_to = obj)]
                self,
                async move {
                    if !obj.imp().danmaku_popover_content.enabled() {
                        return;
                    }
                    if let Err(error) = obj
                        .apply_manual_danmaku(
                            &request,
                            &client,
                            cached.episode_id,
                            cached.item_name,
                        )
                        .await
                    {
                        tracing::warn!("Failed to apply cached danmaku: {error}");
                    }
                }
            ));
            return;
        }

        let (tmdb_item_id, is_episode) = match item.item_type().as_str() {
            MOVIE => (Some(item.id()), false),
            EPISODE => (item.series_id().filter(|id| !id.is_empty()), true),
            _ => (
                None,
                item.season_name().is_some() || item.series_name().is_some(),
            ),
        };
        let anime = Self::danmaku_search_title(item);
        let episode = is_episode
            .then(|| item.index_number())
            .filter(|episode| *episode > 0)
            .map(|episode| episode.to_string());
        let params = SearchSearchEpisodesParams {
            anime: Some(anime),
            tmdb_id: None,
            tmdb_id_type: if is_episode { 0 } else { 1 },
            episode,
            v2: true,
        };

        self.clear_danmaku(DanmakuPopoverStatus::Searching);

        spawn_g_timeout(glib::clone!(
            #[weak(rename_to = obj)]
            self,
            async move {
                if !obj.is_current_danmaku_request(&request) {
                    return;
                }

                let mut search_result = Ok(None);
                if let Some(tmdb_item_id) = tmdb_item_id {
                    let tmdb_id = spawn_tokio(async move {
                        JELLYFIN_CLIENT
                            .get_item_info(&tmdb_item_id)
                            .await
                            .ok()?
                            .provider_ids?
                            .tmdb?
                            .trim()
                            .parse::<i32>()
                            .ok()
                            .filter(|&id| id > 0)
                    })
                    .await;
                    if !obj.is_current_danmaku_request(&request) {
                        return;
                    }

                    if let Some(tmdb_id) = tmdb_id {
                        let tmdb_params = SearchSearchEpisodesParams {
                            anime: None,
                            tmdb_id: Some(tmdb_id),
                            ..params.clone()
                        };
                        let search_client = client.clone();
                        search_result =
                            spawn_tokio(
                                async move { search_client.search_episode(tmdb_params).await },
                            )
                            .await;
                        if !obj.is_current_danmaku_request(&request) {
                            return;
                        }
                    }
                }

                if !matches!(search_result, Ok(Some(_))) {
                    let search_client = client.clone();
                    search_result =
                        spawn_tokio(async move { search_client.search_episode(params).await })
                            .await;
                }
                if !obj.is_current_danmaku_request(&request) {
                    return;
                }

                let (episode_id, item_name) = match search_result {
                    Ok(Some(episode_match)) => episode_match,
                    Ok(None) => {
                        obj.clear_danmaku(DanmakuPopoverStatus::NoMatching);
                        return;
                    }
                    Err(error) => {
                        tracing::warn!("Failed to search danmaku episode: {error}");
                        obj.clear_danmaku(DanmakuPopoverStatus::Unavailable);
                        return;
                    }
                };

                obj.imp()
                    .danmaku_popover_content
                    .set_status(DanmakuPopoverStatus::Loading);

                let source = client.source().name.clone();
                let comments_result =
                    spawn_tokio(async move { client.get_comments(episode_id).await }).await;

                if !obj.is_current_danmaku_request(&request) {
                    return;
                }

                match comments_result {
                    Ok(Some(danmaku)) if !danmaku.is_empty() => {
                        let status = DanmakuPopoverStatus::Loaded(danmaku.len(), item_name, source);
                        obj.apply_danmaku(danmaku, status);
                    }
                    Ok(_) => {
                        obj.clear_danmaku(DanmakuPopoverStatus::NoMatching);
                    }
                    Err(error) => {
                        tracing::warn!("Failed to load danmaku comments: {error}");
                        obj.clear_danmaku(DanmakuPopoverStatus::Unavailable);
                    }
                }
            }
        ));
    }

    fn sync_danmaku_position(&self, time_millis: f64) {
        let imp = self.imp();
        imp.danmakw.start_clock();
        imp.danmakw.preroll_seek(time_millis);
        if self.paused() || imp.loading_box.is_visible() {
            imp.danmakw.pause_clock();
        }
    }

    fn resume_danmaku_after_seek(&self, time_millis: f64) {
        let imp = self.imp();
        if !self.playback_ready() || !self.has_danmaku() || !imp.danmaku_popover_content.enabled() {
            return;
        }
        self.sync_danmaku_position(time_millis);

        if !self.paused() && !imp.loading_box.is_visible() {
            imp.danmakw.start_rendering();
        }
    }

    fn apply_danmaku(&self, danmaku: Vec<Danmaku>, status: DanmakuPopoverStatus) {
        let imp = self.imp();
        imp.danmaku_count.set(danmaku.len());
        imp.video_scale
            .set_danmaku_timeline(danmaku_timeline(&danmaku));
        imp.danmakw.load_danmaku(danmaku);
        imp.danmaku_popover_content.set_status(status);
        self.update_danmaku_rendering(imp.danmaku_popover_content.enabled());
    }

    pub(super) async fn apply_manual_danmaku(
        &self, request: &DanmakuRequest, client: &DanmakuClient, episode_id: i64, item_name: String,
    ) -> anyhow::Result<bool> {
        if !self.is_current_danmaku_request(request) {
            return Ok(false);
        }
        let external_source = self.external_danmaku_source();
        let keep_external = self.has_danmaku() && external_source.is_some();
        if !keep_external {
            self.clear_danmaku(DanmakuPopoverStatus::Loading);
        }

        let load_client = client.clone();
        let comments_result =
            spawn_tokio(async move { load_client.get_comments(episode_id).await }).await;

        if !self.is_current_danmaku_request(request) {
            return Ok(false);
        }

        let (status, result) = match comments_result {
            Ok(Some(danmaku)) if !danmaku.is_empty() => {
                if let Some(track) = self.imp().external_danmaku.borrow_mut().as_mut() {
                    track.preferred = false;
                }
                let status = DanmakuPopoverStatus::ManualLoaded(
                    danmaku.len(),
                    item_name,
                    client.source().name.clone(),
                );
                self.apply_danmaku(danmaku, status);
                return Ok(true);
            }
            Ok(_) => (DanmakuPopoverStatus::NoMatching, Ok(false)),
            Err(error) => (DanmakuPopoverStatus::Unavailable, Err(error)),
        };
        if !keep_external {
            if let Some(uri) = external_source {
                self.load_external_danmaku(uri, request.clone());
            } else {
                self.clear_danmaku(status);
            }
        }
        result
    }

    fn clear_danmaku(&self, status: DanmakuPopoverStatus) {
        let imp = self.imp();
        imp.danmaku_count.set(0);
        imp.danmakw.clear_danmaku();
        imp.danmakw.stop_rendering();
        imp.video_scale.set_danmaku_timeline(Vec::new());
        imp.danmaku_popover_content.set_status(status);
    }

    fn update_danmaku_rendering(&self, enabled: bool) {
        let imp = self.imp();
        let ready = enabled && self.has_danmaku() && self.playback_ready();
        imp.danmakw.set_visible(ready);
        if !ready {
            if !self.playback_ready() {
                imp.danmaku_sync.reset();
            }
            imp.danmakw.stop_rendering();
            return;
        }
        if imp.loading_box.is_visible() && !imp.seeking.get() {
            // Initial loading can finish with PlaybackRestart without a preceding Seek.
            imp.danmaku_sync.begin_seek();
        }
        // A track may finish loading or be enabled before the seek has completed.
        if imp.danmaku_sync.is_pending() {
            imp.danmakw.set_paused(true);
            return;
        }
        self.sync_danmaku_position(imp.last_playback_position.get() * 1000.0);
        if !self.paused() && !imp.loading_box.is_visible() {
            imp.danmakw.start_rendering();
        } else {
            imp.danmakw.stop_rendering();
        }
    }

    pub fn on_danmaku_switch_state_set(&self, state: bool) {
        if state && !self.has_danmaku() {
            self.refresh_danmaku_source(true);
            return;
        }

        if !state && !self.has_danmaku() {
            self.next_danmaku_generation();
            self.clear_danmaku(DanmakuPopoverStatus::Idle);
        }

        self.update_danmaku_rendering(state);
    }

    fn has_danmaku(&self) -> bool {
        self.imp().danmaku_count.get() > 0
    }

    pub fn danmakw(&self) -> Danmakw {
        self.imp().danmakw.get()
    }

    fn next_play_generation(&self) -> u64 {
        let generation = self.imp().play_generation.get().wrapping_add(1);
        self.imp().play_generation.set(generation);
        generation
    }

    fn request_is_current(&self, generation: u64) -> bool {
        let imp = self.imp();
        imp.play_generation.get() == generation
            && imp
                .playback_key
                .borrow()
                .as_ref()
                .is_some_and(|key| key.matches_session(&JELLYFIN_CLIENT.session()))
    }

    fn has_current_mpv_load(&self) -> bool {
        matches!(self.imp().mpv_load.get(), Some(MpvLoad::Started(generation))
            if self.request_is_current(generation))
    }

    fn playback_ready(&self) -> bool {
        self.imp().file_loaded.get() && self.has_current_mpv_load()
    }

    fn load_mpv_file(&self, url: String) {
        let imp = self.imp();
        if imp.mpv_load.get().is_some() {
            imp.pending_url.replace(Some(url));
        } else {
            imp.mpv_load
                .set(Some(MpvLoad::Issued(imp.play_generation.get())));
            imp.video.play(&url, imp.last_playback_position.get());
        }
    }

    fn cancel_mpv_load(&self) {
        let imp = self.imp();
        imp.pending_url.take();
        if matches!(imp.mpv_load.get(), Some(MpvLoad::Started(_))) {
            imp.video.stop();
        }
    }

    fn fail_playback(&self, message: impl Into<String>) {
        let imp = self.imp();
        imp.file_loaded.set(false);
        imp.back.take();
        imp.media_source_fallback.take();
        imp.trickplay.reset(&imp.video_scale);
        imp.video_scale.hide_preview();
        imp.external_danmaku.take();
        self.remove_timeout();
        self.next_danmaku_generation();
        self.clear_danmaku(DanmakuPopoverStatus::Idle);
        self.update_danmaku_rendering(false);
        self.update_seeking(false);
        imp.video.update_paused(true);
        self.set_paused(true);
        self.toast(message);
        self.notify_stopped();
    }

    pub fn play(
        &self, selected: Option<SelectedVideoSubInfo>, item: TuItem, episode_list: Vec<TuItem>,
        video_matcher: Option<String>, start_seconds: f64,
    ) {
        let imp = self.imp();
        self.remove_timeout();
        self.next_danmaku_generation();
        self.update_danmaku_rendering(false);
        imp.danmaku_sync.reset();
        imp.seeking.set(false);
        imp.video_scale.hide_preview();
        let (title1, title2) = if let Some(series_name) = item.series_name() {
            let episode_info = format!(
                "S{}E{}: {}",
                item.parent_index_number(),
                item.index_number(),
                item.name()
            );
            (series_name, Some(episode_info))
        } else {
            (item.name(), None)
        };

        self.imp().title_label1.set_text(&title1);
        self.imp()
            .title_label2
            .set_text(title2.as_deref().unwrap_or_default());
        self.imp().title_label2.set_visible(title2.is_some());

        let media_title = title2
            .map(|t| format!("{title1} - {t}"))
            .unwrap_or_else(|| title1);

        self.imp()
            .video
            .set_property("force-media-title", media_title);

        let id = item.id();
        let series_id = item.series_id();
        imp.last_playback_position.set(start_seconds);
        self.reset_skippable_segments();

        if let Some(video_matcher) = video_matcher {
            imp.video_version_matcher.replace(Some(video_matcher));
        }
        let slang = selected
            .as_ref()
            .map(|s| s.sub_lang.clone())
            .unwrap_or_else(|| SETTINGS.mpv_subtitle_preferred_lang_str());
        let session = JELLYFIN_CLIENT.session();
        let key = PlaybackCacheKey {
            account_name: session.account.servername.clone(),
            user_id: session.account.user_id.clone(),
            endpoint: session.url_headers.as_ref().map(|(url, _)| url.clone()),
            item_id: id.clone(),
            media_source_id: selected.as_ref().map(|s| s.media_source_id.clone()),
            video_index: selected.as_ref().map(|s| s.video_index),
            subtitle_index: selected.as_ref().map(|s| s.sub_index),
            subtitle_language: slang.clone(),
            video_matcher: imp.video_version_matcher.borrow().clone(),
        };
        let resume_cached =
            imp.file_loaded.get() && imp.playback_key.borrow().as_ref() == Some(&key);
        let generation = self.next_play_generation();
        imp.playback_key.replace(Some(key));
        imp.file_loaded.set(resume_cached);
        if !resume_cached {
            imp.external_danmaku.take();
        }

        let track_list_changed = self.mpris_track_list_changed(&episode_list);

        self.set_current_video(Some(item.clone()));
        self.imp().current_episode_list.replace(episode_list);

        {
            #[cfg(target_os = "linux")]
            self.imp().mpris_art_url.take();
            if track_list_changed {
                self.notify_track_list_replaced();
            }
        }
        self.notify_track_changed();
        if !resume_cached || !self.has_danmaku() || self.external_danmaku_source().is_none() {
            self.refresh_danmaku_source(SETTINGS.mpv_danmaku_enabled());
        }
        self.load_skippable_segments(id.clone(), generation);

        if resume_cached {
            imp.mpv_load.set(Some(MpvLoad::Started(generation)));
            imp.loading_box.set_visible(false);
            imp.spinner.set_visible(false);
            imp.video_scale.set_value(start_seconds);
            imp.video.resume_cached(start_seconds);
            self.playback_started();
            return;
        }

        imp.back.take();
        imp.suburl.take();
        imp.media_source_fallback.take();
        self.cancel_mpv_load();
        imp.video.player().push_an_empty_texture();
        imp.video_scale.reset_scale();
        imp.trickplay.reset(&imp.video_scale);
        imp.spinner.set_visible(true);
        imp.loading_box.set_visible(true);
        imp.network_speed_label
            .set_text(&gettext("Initializing..."));

        spawn_g_timeout(glib::clone!(
            #[weak(rename_to = obj)]
            self,
            async move {
                if !obj.request_is_current(generation) {
                    return;
                }
                let imp = obj.imp();
                let sub_stream_index = selected.as_ref().map(|s| s.sub_index);
                let media_source_id = selected.as_ref().map(|s| s.media_source_id.clone());
                let id_clone = id.to_owned();
                let playback_info = spawn_tokio(async move {
                    JELLYFIN_CLIENT
                        .get_playbackinfo(&id_clone, sub_stream_index, media_source_id, true)
                        .await
                })
                .await;
                if !obj.request_is_current(generation) {
                    return;
                }
                let playback_info = match playback_info {
                    Ok(playback_info) => playback_info,
                    Err(e) => {
                        obj.fail_playback(e.to_user_facing());
                        return;
                    }
                };

                let media_source =
                    if let Some(video_stream_index) = selected.as_ref().map(|s| s.video_index) {
                        playback_info.media_sources.get(video_stream_index as usize)
                    } else {
                        let video_version_list: Vec<_> = playback_info
                            .media_sources
                            .iter()
                            .map(|media_source| media_source.name.to_owned())
                            .collect();

                        if let Some(matcher) = imp.video_version_matcher.borrow().as_ref() {
                            make_video_version_choice_from_matcher(video_version_list, matcher)
                                .and_then(|index| playback_info.media_sources.get(index))
                        } else {
                            playback_info.media_sources.first()
                        }
                    };

                let Some(media_source) = media_source else {
                    obj.fail_playback(gettext("No media source found"));
                    return;
                };

                let back = Back {
                    id: id.to_owned(),
                    series_id,
                    playsessionid: playback_info.play_session_id.to_owned(),
                    mediasourceid: media_source.id.to_owned(),
                    livestreamid: media_source.live_stream_id.to_owned(),
                    playmethod: "DirectPlay",
                    tick: media_source.run_time_ticks.unwrap_or(0),
                    start_tick: glib::real_time() as u64 * 10,
                };

                let media_stream =
                    if let Some(sub_stream_index) = selected.as_ref().map(|s| s.sub_index) {
                        media_source.media_streams.get(sub_stream_index as usize)
                    } else {
                        let sub_version_list: Vec<_> = media_source
                            .media_streams
                            .iter()
                            .filter(|stream| stream.stream_type == "Subtitle")
                            .map(|stream| {
                                (
                                    stream.index,
                                    stream.display_title.to_owned().unwrap_or_default(),
                                )
                            })
                            .collect();

                        make_subtitle_version_choice(sub_version_list)
                            .and_then(|index| media_source.media_streams.get(index.0 as usize))
                    };

                let sub_url = match media_stream {
                    Some(stream) if stream.is_external => match &stream.delivery_url {
                        Some(url) => Some(url.clone()),
                        None => {
                            println!("External Subtitle without selected source");
                            imp.obj()
                                .external_sub_url_without_selected_source(
                                    id.to_owned(),
                                    stream,
                                    media_source.id.to_owned(),
                                )
                                .await
                        }
                    },
                    _ => None,
                };

                if !obj.request_is_current(generation) {
                    return;
                }

                let Some((primary_url, fallback)) =
                    media_source_url(media_source, playback_info.play_session_id.as_deref())
                else {
                    obj.fail_playback(gettext("No media source found"));
                    return;
                };

                imp.back.replace(Some(back));
                imp.trickplay
                    .load(id.to_owned(), media_source.id.to_owned(), &imp.video_scale);
                imp.video.set_slang(slang);
                imp.suburl
                    .replace(sub_url.map(|url| JELLYFIN_CLIENT.resolve_url(&url)));
                imp.media_source_fallback.replace(fallback);
                obj.load_mpv_file(primary_url);
            }
        ));
    }

    fn reset_skippable_segments(&self) {
        let imp = self.imp();
        imp.skippable_segments.replace(None);
        imp.current_segment_end.set(None);
        imp.skip_segment_revealer.set_reveal_child(false);
    }

    fn load_skippable_segments(&self, id: String, generation: u64) {
        spawn_g_timeout(glib::clone!(
            #[weak(rename_to = obj)]
            self,
            async move {
                if !obj.request_is_current(generation) {
                    return;
                }
                let Ok(segments) =
                    spawn_tokio(async move { JELLYFIN_CLIENT.get_skippable_segments(&id).await })
                        .await
                else {
                    return;
                };
                let segments = segments
                    .items
                    .into_iter()
                    .filter(|s| {
                        s.end_ticks > s.start_ticks
                            && matches!(
                                s.segment_type,
                                MediaSegmentType::Intro | MediaSegmentType::Outro
                            )
                    })
                    .sorted_by_key(|s| s.start_ticks)
                    .collect::<Vec<_>>();
                if !obj.request_is_current(generation) {
                    return;
                }
                let imp = obj.imp();
                imp.skippable_segments.replace(Some(segments));
                if obj.playback_ready() {
                    obj.update_skip_segment_button(imp.video.position());
                }
            }
        ));
    }

    fn update_skip_segment_button(&self, position: f64) {
        let current_segment =
            self.imp()
                .skippable_segments
                .borrow()
                .as_ref()
                .and_then(|segments| {
                    segments.iter().find_map(|segment| {
                        let start = segment.start_seconds();
                        let end = segment.end_seconds();
                        (position >= start && position + 0.5 < end)
                            .then_some((segment.segment_type, end))
                    })
                });
        let segment_end = current_segment.map(|(_, end)| end);
        self.imp().current_segment_end.set(segment_end);

        if segment_end.is_some() && SETTINGS.auto_skip_intro_outro() {
            return self.on_skip_segment_clicked();
        }

        if let Some((kind, _)) = current_segment {
            let label = match kind {
                MediaSegmentType::Intro => gettext("Skip Intro"),
                MediaSegmentType::Outro => gettext("Skip Outro"),
                _ => unreachable!(),
            };
            self.imp().skip_segment_button.set_label(&label);
        }
        self.imp()
            .skip_segment_revealer
            .set_reveal_child(segment_end.is_some());
    }

    #[template_callback]
    fn on_skip_segment_clicked(&self) {
        let Some(end) = self.imp().current_segment_end.get() else {
            return;
        };

        self.imp().video.set_position(end);
        self.imp().video_scale.set_value(end);
        self.imp().last_playback_position.set(end);
        self.imp().skip_segment_revealer.set_reveal_child(false);
        self.handle_callback(BackType::Back);
    }

    async fn external_sub_url_without_selected_source(
        &self, id: String, media_stream: &MediaStream, media_source_id: String,
    ) -> Option<String> {
        let stream_index = media_stream.index;
        let media_source_id_clone = media_source_id.to_owned();
        let playback_info = spawn_tokio(async move {
            JELLYFIN_CLIENT
                .get_playbackinfo(&id, Some(stream_index), Some(media_source_id), true)
                .await
        })
        .await
        .ok()?;

        let media_source = playback_info
            .media_sources
            .iter()
            .find(|source| source.id == media_source_id_clone);

        media_source?
            .media_streams
            .get(stream_index as usize)?
            .delivery_url
            .clone()
    }

    async fn set_audio_and_video_tracks_dropdown(&self, value: MpvTracks) {
        let imp = self.imp();
        let generation = imp.play_generation.get();
        self.bind_tracks(
            value.audio_tracks,
            &imp.audio_listbox.get(),
            MpvTrackKind::Audio,
            generation,
        )
        .await;
        if self.request_is_current(generation) {
            self.bind_tracks(
                value.sub_tracks,
                &imp.sub_listbox.get(),
                MpvTrackKind::Subtitle,
                generation,
            )
            .await;
        }
    }

    // TODO: Use GAction instead of listening to each button
    async fn bind_tracks(
        &self, tracks: Vec<MpvTrack>, listbox: &gtk::ListBox, kind: MpvTrackKind, generation: u64,
    ) {
        let track_id = self.imp().video.get_track_id(kind.track_kind()).await;
        if !self.request_is_current(generation) {
            return;
        }
        while let Some(row) = listbox.first_child() {
            listbox.remove(&row);
        }

        let row = CheckRow::new();
        row.set_title("None");
        if track_id == 0 {
            row.imp().check.get().set_active(true);
        }
        let none_check = &row.imp().check.get();
        row.connect_activated(glib::clone!(
            #[weak(rename_to = obj)]
            self,
            move |_| {
                obj.set_track(kind, 0);
            }
        ));
        listbox.append(&row);

        for track in tracks {
            let row = CheckRow::new();
            row.set_title(&track.title);
            row.set_subtitle(&track.lang);
            row.imp().track_id.replace(track.id);
            let check = &row.imp().check.get();
            check.set_group(Some(none_check));
            if track.id == track_id {
                check.set_active(true);
            }
            row.connect_activated(glib::clone!(
                #[weak(rename_to = obj)]
                self,
                move |_| {
                    obj.set_track(kind, track.id);
                }
            ));
            listbox.append(&row);
        }
    }

    fn set_track(&self, kind: MpvTrackKind, track_id: i64) {
        let track = if track_id == 0 {
            TrackSelection::None
        } else {
            TrackSelection::Track(track_id)
        };

        self.imp()
            .video
            .set_property(kind.property(), track.to_string());
    }

    async fn load_video(&self, offset: isize) {
        let Some(current_video) = self.imp().current_video.borrow().to_owned() else {
            return;
        };

        let next_item = {
            let video_list = self.imp().current_episode_list.borrow();
            video_list.iter().enumerate().find_map(|(i, item)| {
                // Don't use id() here, because the same video maybe have different id
                if item.index_number() == current_video.index_number()
                    && item.parent_index_number() == current_video.parent_index_number()
                {
                    let new_index = (i as isize + offset) as usize;
                    video_list.get(new_index).cloned()
                } else {
                    None
                }
            })
        };

        let Some(next_item) = next_item else {
            self.toast(gettext("No more video found"));
            self.on_stop_clicked();
            return;
        };

        self.in_play_item(next_item).await;
    }

    pub async fn in_play_item(&self, item: TuItem) {
        self.handle_callback(BackType::Stop);
        let episode_list = self.imp().current_episode_list.borrow().clone();
        self.play(None, item, episode_list, None, 0.0);
    }

    pub async fn on_next_video(&self) {
        self.load_video(1).await;
    }

    pub async fn on_previous_video(&self) {
        self.load_video(-1).await;
    }

    #[template_callback]
    fn on_progress_value_changed(&self, progress_scale: &MutsumiVideoScale) {
        let label = &self.imp().progress_time_label.get();
        let position = progress_scale.value();
        label.set_text(&format_duration(position as i64));
    }

    #[template_callback]
    fn on_info_clicked(&self) {
        let mpv = &self.imp().video;
        mpv.display_stats_toggle();
    }

    fn listen_events(&self) {
        glib::spawn_future_local(glib::clone!(
            #[weak(rename_to = obj)]
            self,
            async move {
                while let Ok(value) = MPV_EVENT_CHANNEL.rx.recv_async().await {
                    match value {
                        ListenEvent::StartFile => obj.on_start_file(),
                        ListenEvent::Eof(value) => obj.on_end_file(value),
                        ListenEvent::Error(value) => obj.on_error(&value),
                        ListenEvent::Volume(value) => obj.volume_cb(value),
                        ListenEvent::Speed(value) => obj.speed_cb(value),
                        ListenEvent::Shutdown => obj.on_shutdown(),
                        _ if !obj.has_current_mpv_load() => {}
                        ListenEvent::Duration(value) => {
                            obj.update_duration(value);
                        }
                        ListenEvent::DemuxerCacheIdle(_) => {}
                        ListenEvent::Seek(_) | ListenEvent::PausedForCache(true, _) => {
                            if matches!(value, ListenEvent::Seek(_)) {
                                obj.imp().danmaku_sync.begin_seek();
                            }
                            obj.update_seeking(true);
                        }
                        ListenEvent::PausedForCache(false, time_millis)
                        | ListenEvent::PlaybackRestart(time_millis) => {
                            let was_seeking = obj.get_seeking();
                            obj.update_seeking(false);
                            if matches!(value, ListenEvent::PlaybackRestart(_))
                                && let Some(position) =
                                    obj.imp().danmaku_sync.finish_seek(time_millis)
                            {
                                obj.resume_danmaku_after_seek(position);
                            }
                            if was_seeking && obj.imp().file_loaded.get() {
                                obj.handle_callback(BackType::Back);
                                obj.notify_seeked((time_millis / 1000.0) as i64);
                            }
                        }
                        ListenEvent::PlaybackEnded => {
                            obj.on_playback_ended(obj.imp().play_generation.get());
                        }
                        ListenEvent::Pause(value) => {
                            obj.imp().video.update_paused(value);
                            obj.on_pause_update(value);
                        }
                        ListenEvent::CacheSpeed(value) => {
                            obj.on_cache_speed_update(value);
                        }
                        ListenEvent::FileLoaded => {
                            obj.on_file_loaded();
                        }
                        ListenEvent::TrackList(mut value) => {
                            obj.load_external_danmaku_track(value.danmaku_track.take());
                            obj.set_audio_and_video_tracks_dropdown(value).await;
                        }
                        ListenEvent::DemuxerCacheTime(value) => {
                            obj.on_cache_time_update(value);
                        }
                        ListenEvent::TimePos(value) => {
                            obj.scale_cb(value);
                        }
                        ListenEvent::ChapterList(value) => {
                            obj.on_chapter_list(value);
                        }
                        ListenEvent::Playlist(_) => {}
                    }
                }
            }
        ));
    }

    fn on_shutdown(&self) {
        close_on_error!(
            self,
            gettext("MPV has been shutdown, Application will exit.\nTsukimi can't restart MPV.",)
        );
    }

    fn on_cache_time_update(&self, value: i64) {
        self.imp().video_scale.set_cache_end_time(value);
    }

    fn on_chapter_list(&self, value: ChapterList) {
        self.imp().video_scale.set_chapter_list(value);
    }

    fn update_duration(&self, value: f64) {
        let imp = self.imp();
        let duration = format_duration(value as i64);
        let width_chars = duration.chars().count() as i32;
        imp.video_scale.set_range(0.0, value);
        imp.video_scale.refresh_danmaku_distribution();
        imp.progress_time_label.set_width_chars(width_chars);
        imp.duration_label.set_width_chars(width_chars);
        imp.duration_label.set_text(&duration);
    }

    fn speed_cb(&self, value: f64) {
        let imp = self.imp();
        imp.playback_speed_adj.set_value(value);
        imp.playback_speed_button_content
            .set_label(&format!("{value:.2}x"));
        imp.playback_speed_indicator
            .set_visible((value * 100.0).round() as i64 != 100);
        if let Some(window) = self.root().and_downcast_ref::<Window>() {
            window.imp().mpv_control_sidebar.set_playback_speed(value);
        }
    }

    fn volume_cb(&self, value: f64) {
        let imp = self.imp();
        imp.volume_adj.set_value(value);
        imp.volume_bar.set_level(value / 100.0);
        if value > 0.0 {
            imp.last_nonzero_volume.set(value);
        }
        self.update_volume_button(value);
        self.notify_volume_changed(value / 100.0);
    }

    fn scale_cb(&self, value: i64) {
        let imp = self.imp();
        imp.video.update_position(value as f64);
        imp.last_playback_position.set(value as f64);
        if !imp.video_scale.is_dragging() {
            imp.video_scale.set_value(value as f64);
        }
        if imp.file_loaded.get() {
            self.update_skip_segment_button(value as f64);
        }

        if let Some(time_millis) = imp.danmaku_sync.observe_position(value as f64 * 1000.0) {
            self.resume_danmaku_after_seek(time_millis);
        }
    }

    #[template_callback]
    fn video_scroll_cb(&self, _dx: f64, dy: f64, controller: &gtk::EventControllerScroll) -> bool {
        let factor = match controller.unit() {
            gtk::gdk::ScrollUnit::Wheel => 5.0,
            _ => 0.2,
        };
        self.imp().video.volume_scroll(-dy * factor);
        true
    }

    #[template_callback]
    fn on_volume_scale_value_changed(&self, btn: &gtk::Scale) {
        let imp = self.imp();
        imp.video.set_volume(btn.value());
    }

    #[template_callback]
    fn on_volume_button_clicked(&self) {
        let imp = self.imp();
        let volume = imp.volume_adj.value();
        if volume > 0.0 {
            imp.last_nonzero_volume.set(volume);
            imp.video.set_volume(0.0);
        } else {
            imp.video.set_volume(imp.last_nonzero_volume.get().max(1.0));
        }
    }

    #[template_callback]
    fn playback_speed_indicator_cb(&self, _: &gtk::Button) {
        let imp = self.imp();
        imp.video.set_speed(1.0);
    }

    fn update_volume_button(&self, value: f64) {
        let imp = self.imp();
        let icon_name = match value {
            0.0 => "audio-volume-muted-symbolic",
            value if value < 33.0 => "audio-volume-low-symbolic",
            value if value < 66.0 => "audio-volume-medium-symbolic",
            _ => "audio-volume-high-symbolic",
        };
        imp.volume_button.set_icon_name(icon_name);
    }

    fn on_start_file(&self) {
        let imp = self.imp();
        if let Some(MpvLoad::Issued(generation)) = imp.mpv_load.get() {
            imp.mpv_load.set(Some(MpvLoad::Started(generation)));
            // A stop sent before StartFile can remove the entry without a lifecycle event.
            if !self.request_is_current(generation) {
                imp.video.stop();
            }
        }
    }

    fn on_file_loaded(&self) {
        let imp = self.imp();
        if imp.file_loaded.replace(true) {
            return;
        }
        imp.media_source_fallback.take();
        if let Some(suburl) = imp.suburl.take() {
            imp.video.add_sub(&suburl);
        }
        self.playback_started();
    }

    fn playback_started(&self) {
        let imp = self.imp();
        self.on_pause_update(imp.video.paused());
        self.update_danmaku_rendering(imp.danmaku_popover_content.enabled());
        self.handle_callback(BackType::Start);
    }

    fn update_seeking(&self, seeking: bool) {
        let imp = self.imp();
        let was_loading = imp.loading_box.is_visible();
        imp.seeking.set(seeking);
        imp.loading_box.set_visible(seeking);
        imp.spinner.set_visible(seeking);

        if !self.playback_ready() || !imp.danmaku_popover_content.enabled() {
            return;
        }

        if seeking {
            imp.danmakw.set_paused(true);
        } else if was_loading
            && !imp.danmaku_sync.is_pending()
            && !self.paused()
            && self.has_danmaku()
        {
            // Resume the paused clock without replaying the scene after a cache stall.
            imp.danmakw.start_rendering();
        }
    }

    fn get_seeking(&self) -> bool {
        self.imp().seeking.get()
    }

    fn finish_mpv_load(&self) -> Option<u64> {
        let imp = self.imp();
        let Some(MpvLoad::Started(generation)) = imp.mpv_load.get() else {
            return None;
        };
        imp.mpv_load.set(None);
        imp.file_loaded.set(false);
        if self.request_is_current(generation) {
            return Some(generation);
        }
        imp.external_danmaku.take();
        if let Some(url) = imp.pending_url.take()
            && self.request_is_current(imp.play_generation.get())
        {
            self.load_mpv_file(url);
        }
        None
    }

    fn on_end_file(&self, value: u32) {
        let Some(generation) = self.finish_mpv_load() else {
            return;
        };
        self.imp().external_danmaku.take();
        self.next_danmaku_generation();
        self.clear_danmaku(DanmakuPopoverStatus::Idle);
        self.remove_timeout();
        self.update_seeking(false);
        self.update_danmaku_rendering(false);
        self.imp().video.update_paused(true);
        self.set_paused(true);
        if value == 0 {
            self.on_playback_ended(generation);
        }
    }

    fn on_playback_ended(&self, generation: u64) {
        spawn(glib::clone!(
            #[weak(rename_to = obj)]
            self,
            async move {
                if obj.request_is_current(generation) {
                    match SETTINGS.mpv_action_after_video_end() {
                        0 => obj.on_next_video().await,
                        2 => obj.on_stop_clicked(),
                        _ => {}
                    }
                }
            }
        ));
    }

    fn on_error(&self, value: &str) {
        let Some(generation) = self.finish_mpv_load() else {
            return;
        };
        if value.contains("-13")
            && let Some(fallback) = self.imp().media_source_fallback.take()
        {
            tracing::info!("Direct media path failed; retrying through the media server");
            self.load_external_danmaku_track(None);
            match fallback {
                MediaSourceFallback::DirectPlay(url) => self.load_mpv_file(url),
                MediaSourceFallback::PlaybackInfo => {
                    let error = value.to_owned();
                    spawn(glib::clone!(
                        #[weak(rename_to = obj)]
                        self,
                        async move {
                            obj.retry_fallback(error, generation).await;
                        }
                    ));
                }
            }
            return;
        }
        self.fail_playback(value);
    }

    async fn retry_fallback(&self, original_error: String, generation: u64) {
        if !self.request_is_current(generation) {
            return;
        }
        let Some(back) = self.imp().back.borrow().as_ref().cloned() else {
            self.fail_playback(&original_error);
            return;
        };
        let item_id = back.id;
        let media_source_id = back.mediasourceid;
        let requested_media_source_id = media_source_id.to_owned();
        let live_stream_id = back.livestreamid;
        let playback_info = spawn_tokio(async move {
            JELLYFIN_CLIENT
                .get_fallback_playbackinfo(&item_id, &media_source_id, live_stream_id.as_deref())
                .await
        })
        .await;
        if !self.request_is_current(generation) {
            return;
        }
        let playback_info = match playback_info {
            Ok(playback_info) => playback_info,
            Err(error) => {
                tracing::warn!(%error, "Fallback playback negotiation failed");
                self.fail_playback(error.to_user_facing());
                return;
            }
        };
        let Some(media_source) = playback_info
            .media_sources
            .into_iter()
            .find(|source| source.id == requested_media_source_id)
        else {
            self.fail_playback(&original_error);
            return;
        };
        let fallback = media_source
            .transcoding_url
            .as_deref()
            .map(|url| (url, "Transcode"))
            .or_else(|| {
                media_source
                    .direct_stream_url
                    .as_deref()
                    .map(|url| (url, "DirectStream"))
            });
        let Some((fallback_url, playmethod)) = fallback else {
            self.fail_playback(&original_error);
            return;
        };
        if let Some(back) = self.imp().back.borrow_mut().as_mut() {
            back.playsessionid = playback_info.play_session_id;
            back.mediasourceid = media_source.id;
            back.livestreamid = media_source.live_stream_id;
            back.playmethod = playmethod;
        }
        self.load_mpv_file(fallback_url.to_owned());
    }

    pub fn on_pause_update(&self, value: bool) {
        self.set_paused(value);
        if !self.playback_ready() {
            return;
        }
        if !value {
            self.update_timeout();
            self.notify_playing();
        } else {
            self.remove_timeout();
            self.notify_player_paused();
        }
    }

    fn on_cache_speed_update(&self, value: i64) {
        let label = &self.imp().network_speed_label;
        if value >= 2 * 1024 * 1024 {
            label.set_text(&format!("{:.2} MiB/s", value as f64 / (1024.0 * 1024.0)));
        } else {
            label.set_text(&format!("{} KiB/s", value / 1024));
        }
    }

    #[template_callback]
    fn on_motion(&self, x: f64, y: f64) {
        let imp = self.imp();
        let old_x = imp.x.get();
        let old_y = imp.y.get();

        if old_x == x && old_y == y {
            return;
        }

        imp.x.set(x);
        imp.y.set(y);

        let now = glib::monotonic_time();

        if now - imp.last_motion_time.get() < MIN_MOTION_TIME {
            return;
        }

        let is_threshold = (old_x - x).abs() > 3.0 || (old_y - y).abs() > 3.0;

        if is_threshold {
            if !self.toolbar_revealed() {
                self.set_reveal_overlay(true);
            }

            self.reset_fade_timeout();

            imp.last_motion_time.set(now);
        }
    }

    #[template_callback]
    fn on_leave(&self) {
        let imp = self.imp();
        imp.x.set(-1.0);
        imp.y.set(-1.0);

        if self.toolbar_revealed() && imp.timeout.borrow().is_none() {
            self.reset_fade_timeout();
        }
    }

    #[template_callback]
    fn on_enter(&self) {
        if self.toolbar_revealed() {
            self.reset_fade_timeout();
        } else {
            self.set_reveal_overlay(true);
        }
    }

    fn reset_fade_timeout(&self) {
        let imp = self.imp();
        if let Some(timeout) = imp.timeout.take() {
            glib::source::SourceId::remove(timeout);
        }
        let timeout = glib::timeout_add_seconds_local_once(
            3,
            glib::clone!(
                #[weak(rename_to = obj)]
                self,
                move || {
                    obj.fade_overlay_delay_cb();
                }
            ),
        );
        *imp.timeout.borrow_mut() = Some(timeout);
    }

    fn toolbar_revealed(&self) -> bool {
        self.imp().bottom_revealer.is_child_revealed()
    }

    fn fade_overlay_delay_cb(&self) {
        *self.imp().timeout.borrow_mut() = None;

        let binding = self.ancestor(adw::OverlaySplitView::static_type());
        let Some(view) = binding.and_downcast_ref::<adw::OverlaySplitView>() else {
            return;
        };

        if view.shows_sidebar() {
            return;
        }

        if self.toolbar_revealed() && self.can_fade_overlay() {
            self.set_reveal_overlay(false);
        }
    }

    fn can_fade_overlay(&self) -> bool {
        let imp = self.imp();

        if imp.popover_count.get() > 0 {
            return false;
        }

        let x = imp.x.get();
        let y = imp.y.get();

        if let Some(widget) = self.pick(x, y, gtk::PickFlags::DEFAULT)
            && !widget.is::<MPVPlaySink>()
            && !widget.is::<Danmakw>()
            && widget.ancestor(MPVPlaySink::static_type()).is_none()
            && widget.ancestor(Danmakw::static_type()).is_none()
        {
            return false;
        }

        if let Some(window) = self.root().and_downcast::<gtk::Window>()
            && let Some(focus) = gtk::prelude::GtkWindowExt::focus(&window)
            && focus.ancestor(adw::Dialog::static_type()).is_some()
        {
            return false;
        }

        let binding = self.ancestor(gtk::Stack::static_type());
        let Some(view) = binding.and_downcast_ref::<gtk::Stack>() else {
            return false;
        };

        view.visible_child_name() == Some("mpv".into())
    }

    fn set_reveal_overlay(&self, reveal: bool) {
        let imp = self.imp();
        if !reveal {
            imp.video_scale.hide_preview();
        }
        imp.bottom_revealer.set_reveal_child(reveal);
        imp.top_revealer.set_reveal_child(reveal);

        let cursor = if reveal {
            gtk::gdk::Cursor::from_name("default", None)
        } else {
            gtk::gdk::Cursor::from_name("none", None)
        };

        self.set_cursor(cursor.as_ref());
    }

    #[template_callback]
    fn on_play_pause_clicked(&self) {
        let video = &self.imp().video;
        video.pause();
    }

    #[template_callback]
    pub fn on_stop_clicked(&self) {
        let imp = self.imp();
        let current_video = self.current_video();
        let back = self.position_back();
        let generation = self.next_play_generation();
        self.set_current_video(None::<TuItem>);
        imp.media_source_fallback.take();
        imp.video_scale.hide_preview();
        self.remove_timeout();
        self.reset_skippable_segments();
        self.next_danmaku_generation();
        self.update_danmaku_rendering(false);
        self.update_seeking(false);
        self.set_paused(true);
        if imp.file_loaded.get() {
            imp.video.park_cached();
        } else {
            imp.trickplay.reset(&imp.video_scale);
            imp.back.take();
            imp.external_danmaku.take();
            self.clear_danmaku(DanmakuPopoverStatus::Idle);
            self.cancel_mpv_load();
        }
        if let Some(timeout) = imp.timeout.take() {
            timeout.remove();
        }
        self.set_reveal_overlay(true);
        let root = self.root();
        let window = root
            .and_downcast_ref::<crate::ui::widgets::window::Window>()
            .unwrap();
        window.imp().stack.set_visible_child_name("main");
        window.allow_suspend();
        window.refresh_homepage_if_needed();

        spawn(glib::clone!(
            #[weak(rename_to = obj)]
            self,
            #[weak]
            window,
            async move {
                // Report the stopped file's progress before refreshing item state.
                if let Some(back) = back {
                    let _ = spawn_tokio(async move {
                        JELLYFIN_CLIENT.position_back(&back, BackType::Stop).await
                    })
                    .await;
                }
                if obj.request_is_current(generation)
                    && let Some(current_video) = current_video
                {
                    window.update_item_page(current_video).await;
                }
            }
        ));
        self.notify_stopped();
    }

    pub fn update_position_callback(&self) -> glib::ControlFlow {
        self.handle_callback(BackType::Back);
        glib::ControlFlow::Continue
    }

    fn position_back(&self) -> Option<Back> {
        let imp = self.imp();
        self.current_video()?;
        if !self.request_is_current(imp.play_generation.get()) {
            return None;
        }
        let position = imp.last_playback_position.get();
        let mut back = imp.back.borrow().as_ref()?.to_owned();
        back.tick = position as u64 * 10000000;
        Some(back)
    }

    fn handle_callback(&self, backtype: BackType) {
        if let Some(back) = self.position_back() {
            crate::utils::spawn_tokio_without_await(async move {
                let _ = JELLYFIN_CLIENT.position_back(&back, backtype).await;
            });
        }
    }

    pub fn update_timeout(&self) {
        self.remove_timeout();
        let closure = glib::clone!(
            #[weak(rename_to = obj)]
            self,
            move || {
                self.imp()
                    .back_timeout
                    .replace(Some(glib::timeout_add_seconds_local(10, move || {
                        obj.update_position_callback()
                    })));
            }
        );
        closure();
    }

    pub fn remove_timeout(&self) {
        if let Some(timeout) = self.imp().back_timeout.take() {
            glib::source::SourceId::remove(timeout);
        }
    }

    #[template_callback]
    fn right_click_cb(&self, _n: i32, x: f64, y: f64) {
        if let Some(popover) = self.imp().popover.borrow().as_ref() {
            popover.set_pointing_to(Some(&Rectangle::new(x as i32, y as i32, 0, 0)));
            popover.popup();
        };
    }

    fn click_state(&self) -> ClickState {
        self.imp().click_state.get()
    }

    fn set_click_state(&self, state: ClickState) {
        self.imp().click_state.set(state);
    }

    #[template_callback]
    fn left_click_pressed_cb(&self) {
        self.set_click_state(ClickState::Pressed);
    }

    #[template_callback]
    fn left_click_released_cb(&self, n_press: i32, _x: f64, _y: f64, gesture: GestureClick) {
        let state = self.click_state();

        match n_press {
            1 if gesture
                .current_event_device()
                .is_some_and(|d| d.source() == gdk::InputSource::Touchpad) =>
            {
                self.set_click_state(ClickState::Idle);
                self.set_reveal_overlay(!self.toolbar_revealed());
            }
            1 if state == ClickState::PressedAfterStop => {
                self.set_click_state(ClickState::Idle);
                self.on_play_pause_clicked();
            }
            1 => self.set_click_state(ClickState::SinglePending),
            2 => {
                self.set_click_state(ClickState::Idle);
                self.toggle_fullscreen();
            }
            _ => self.set_click_state(ClickState::Idle),
        }
    }

    #[template_callback]
    fn left_click_stopped_cb(&self) {
        match self.click_state() {
            ClickState::Pressed => {
                self.set_click_state(ClickState::PressedAfterStop);
            }
            ClickState::SinglePending => {
                self.set_click_state(ClickState::Idle);
                self.on_play_pause_clicked();
            }
            _ => (),
        }
    }

    #[template_callback]
    fn on_playlist_clicked(&self) {
        let binding = self.root();
        let Some(window) = binding.and_downcast_ref::<Window>() else {
            return;
        };
        window.view_playlist();
    }

    fn on_sidebar_clicked(&self) {
        let binding = self.root();
        let Some(window) = binding.and_downcast_ref::<Window>() else {
            return;
        };
        window.view_control_sidebar();
    }

    fn view(&self) -> Option<adw::OverlaySplitView> {
        self.ancestor(adw::OverlaySplitView::static_type())
            .and_downcast()
    }

    fn window(&self) -> Option<Window> {
        self.root().and_downcast()
    }

    fn toggle_fullscreen(&self) {
        if let Some(window) = self.window() {
            window.toggle_fullscreen();
        }
    }

    pub fn key_pressed_cb(&self, key: gtk::gdk::Key, state: gtk::gdk::ModifierType) -> bool {
        if key.to_lower() == gtk::gdk::Key::f || key == gtk::gdk::Key::Escape {
            return true;
        }

        let Some(view) = self.view() else {
            return false;
        };

        if view.shows_sidebar() {
            return false;
        }

        self.imp().video.press_key(key.into_glib(), state);
        true
    }

    pub fn key_released_cb(&self, key: gtk::gdk::Key, state: gtk::gdk::ModifierType) {
        let Some(view) = self.view() else {
            return;
        };

        if key == gtk::gdk::Key::Escape {
            if view.shows_sidebar() {
                view.set_show_sidebar(false);
            } else if let Some(window) = self.window()
                && window.is_fullscreen()
            {
                window.toggle_fullscreen();
            }
            return;
        }

        if key.to_lower() == gtk::gdk::Key::f {
            self.toggle_fullscreen();
            return;
        }

        if view.shows_sidebar() {
            return;
        }

        self.imp().video.release_key(key.into_glib(), state)
    }

    pub fn set_popover(&self) {
        let imp = self.imp();
        let builder = Builder::from_resource("/moe/tsuna/tsukimi/ui/mpv_menu.ui");
        let menu = builder.object::<gio::MenuModel>("mpv-menu");
        match menu {
            Some(popover) => {
                let popover = PopoverMenu::builder()
                    .menu_model(&popover)
                    .halign(gtk::Align::Start)
                    .has_arrow(false)
                    .build();
                popover.connect_map(glib::clone!(
                    #[weak(rename_to = obj)]
                    self,
                    move |_| obj.on_popover_opened()
                ));
                popover.connect_unmap(glib::clone!(
                    #[weak(rename_to = obj)]
                    self,
                    move |_| obj.on_popover_closed()
                ));
                popover.set_parent(self);
                popover.add_child(&imp.menu_actions, "menu-actions");
                let _ = imp.popover.replace(Some(popover));
            }
            None => eprintln!("Failed to load popover"),
        }
    }

    #[template_callback]
    fn on_popover_opened(&self) {
        let count = self.imp().popover_count.get();
        self.imp().popover_count.set(count.saturating_add(1));
    }

    #[template_callback]
    fn on_popover_closed(&self) {
        let count = self.imp().popover_count.get();
        self.imp().popover_count.set(count.saturating_sub(1));
    }

    pub fn on_backward(&self) {
        let video = &self.imp().video;
        let step = SETTINGS.mpv_seek_backward_step() as i64;
        video.seek_backward(step);
    }

    pub fn on_forward(&self) {
        let video = &self.imp().video;
        let step = SETTINGS.mpv_seek_forward_step() as i64;
        video.seek_forward(step);
    }

    pub fn chapter_prev(&self) {
        self.key_pressed_cb(PREV_CHAPTER_KEY, gtk::gdk::ModifierType::empty());
    }

    pub fn chapter_next(&self) {
        self.key_pressed_cb(NEXT_CHAPTER_KEY, gtk::gdk::ModifierType::empty());
    }

    pub fn mpv(&self) -> &mutsumi::ContextedMPV {
        self.imp().video.mpv()
    }

    pub fn notify_playing(&self) {
        self.notify_mpris_playing();
    }

    pub fn notify_track_changed(&self) {
        self.notify_mpris_track_changed();
    }

    pub fn notify_player_paused(&self) {
        self.notify_mpris_paused();
    }

    pub fn notify_volume_changed(&self, volume: f64) {
        self.notify_mpris_volume(volume);
    }

    pub fn notify_stopped(&self) {
        self.notify_mpris_stopped();
    }

    pub fn notify_seeked(&self, position: i64) {
        self.notify_mpris_seeked(position);
    }

    pub fn notify_track_list_replaced(&self) {
        self.notify_mpris_track_list_replaced();
    }
}

fn direct_play_url(source: &MediaSource, play_session_id: Option<&str>) -> Option<String> {
    let container = source.container.as_deref()?;
    JELLYFIN_CLIENT
        .get_item_direct_play_url(
            container,
            source.item_id.as_ref().unwrap_or(&source.id),
            &source.id,
            play_session_id,
        )
        .ok()
}

fn media_source_url(
    source: &MediaSource, play_session_id: Option<&str>,
) -> Option<(String, Option<MediaSourceFallback>)> {
    if let Some(path) = source.path.as_deref()
        && Url::parse(path).is_ok()
    {
        let fallback = if source.live_stream_id.is_some() {
            Some(MediaSourceFallback::PlaybackInfo)
        } else {
            direct_play_url(source, play_session_id).map(MediaSourceFallback::DirectPlay)
        };
        return Some((path.to_owned(), fallback));
    }
    direct_play_url(source, play_session_id).map(|url| (url, None))
}
