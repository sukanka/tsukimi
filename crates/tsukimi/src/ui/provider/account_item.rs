use std::cell::{
    Cell,
    RefCell,
};

use gtk::glib::{
    self,
    prelude::ObjectExt,
    subclass::prelude::*,
};

use crate::client::{
    Account,
    account::ServerType,
};

mod imp {
    use gtk::glib::Properties;

    use super::*;

    #[derive(Properties, Default)]
    #[properties(wrapper_type = super::AccountItem)]
    pub struct AccountItem {
        #[property(get, set, default = false)]
        is_active: Cell<bool>,
        pub account: RefCell<Account>,
    }

    #[glib::derived_properties]
    impl ObjectImpl for AccountItem {}

    #[glib::object_subclass]
    impl ObjectSubclass for AccountItem {
        const NAME: &'static str = "AccountItem";
        type Type = super::AccountItem;
    }
}

glib::wrapper! {
    pub struct AccountItem(ObjectSubclass<imp::AccountItem>);
}

impl AccountItem {
    pub fn from_simple(account: Account) -> Self {
        let item: Self = glib::Object::new();
        item.imp().account.replace(account);
        item
    }

    pub fn icon_name(&self) -> &'static str {
        match self.imp().account.borrow().server_type.unwrap_or_default() {
            ServerType::Jellyfin => "jellyfin-symbolic",
            ServerType::Emby => "emby-symbolic",
        }
    }

    pub fn account(&self) -> Account {
        self.imp().account.borrow().clone()
    }
}
