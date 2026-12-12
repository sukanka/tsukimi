use gtk::glib;

use crate::ui::provider::tu_item::image_type::BACKDROP;

#[derive(Clone, PartialEq, Eq, glib::Boxed)]
#[boxed_type(name = "TsukimiPictureSource", nullable)]
pub enum PictureSource {
    Item {
        id: String,
        tag: String,
        image_type: &'static str,
        image_index: Option<u8>,
    },
    User {
        id: String,
        tag: String,
    },
    Url {
        url: String,
    },
}

impl PictureSource {
    pub fn cache_key(&self) -> String {
        match self {
            Self::Item {
                id,
                tag,
                image_type,
                image_index,
            } => format!("{}-{}-{}-{}", id, image_type, image_index.unwrap_or(0), tag),
            Self::User { id, tag } => format!("{id}-Primary-0-{tag}"),
            Self::Url { .. } => unreachable!(),
        }
    }

    pub(super) fn request_size(&self, max_dimension: Option<u32>) -> (u32, u32) {
        match self {
            Self::Item {
                image_type: BACKDROP,
                ..
            } => (1280, 800),
            Self::Item { .. } => {
                let size = max_dimension.unwrap_or_default().max(300);
                (size, size)
            }
            Self::User { .. } => (50, 50),
            Self::Url { .. } => unreachable!(),
        }
    }

    pub(super) fn cache_key_for(&self, size: (u32, u32)) -> String {
        // Keep existing cache entries valid only for their original request dimensions.
        let key = self.cache_key();
        if size == self.request_size(None) {
            key
        } else {
            format!("{key}-{}x{}", size.0, size.1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::provider::tu_item::image_type::{
        BANNER,
        PRIMARY,
        THUMB,
    };

    fn item(image_type: &'static str) -> PictureSource {
        PictureSource::Item {
            id: "item".into(),
            tag: "tag".into(),
            image_type,
            image_index: Some(1),
        }
    }

    #[test]
    fn covers_cache_each_requested_resolution_separately() {
        for image_type in [PRIMARY, THUMB, BANNER] {
            let image = item(image_type);
            let small = image.request_size(Some(286));
            let large = image.request_size(Some(600));
            assert_eq!(small, (300, 300));
            assert_eq!(large, (600, 600));
            assert_eq!(
                image.cache_key_for(small),
                format!("item-{image_type}-1-tag")
            );
            assert_ne!(image.cache_key_for(large), image.cache_key_for(small));
            assert_ne!(
                image.cache_key_for(large),
                image.cache_key_for(image.request_size(Some(900)))
            );
        }
    }

    #[test]
    fn backdrops_and_avatars_keep_their_original_sizes_and_keys() {
        let avatar = PictureSource::User {
            id: "user".into(),
            tag: "tag".into(),
        };
        for (image, size) in [(item(BACKDROP), (1280, 800)), (avatar, (50, 50))] {
            assert_eq!(image.request_size(Some(600)), size);
            assert_eq!(image.cache_key_for(size), image.cache_key());
        }
    }
}
