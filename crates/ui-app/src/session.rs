//! The session of the browser tab: the management token and what the service said about it.
//!
//! The token lives in the tab's session storage and nowhere else: it is gone when the tab is
//! closed, it is not shared with other tabs, and it is sent to the server the page came from
//! as a bearer header only (no cookie, so no other page can make the browser send it).

use leptos::prelude::*;
use matter_rs_ui_core::api::{Failure, Request, Token};
use serde::de::DeserializeOwned;

use crate::http::send;

/// The key of the token in the session storage.
const TOKEN_KEY: &str = "matter-rs.management-token";

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.session_storage().ok().flatten()
}

fn stored_token() -> Option<Token> {
    let text = storage()?.get_item(TOKEN_KEY).ok().flatten()?;
    Token::new(&text)
}

/// What every page shares.
#[derive(Clone, Copy)]
pub(crate) struct Session {
    /// The token the user entered.
    pub(crate) token: RwSignal<Option<Token>>,
    /// Whether the service refused a request for want of the right token.
    pub(crate) token_wanted: RwSignal<bool>,
}

impl Session {
    /// The session of this tab, with the token of an earlier page load.
    pub(crate) fn restore() -> Self {
        Self {
            token: RwSignal::new(stored_token()),
            token_wanted: RwSignal::new(false),
        }
    }

    /// Keeps `token` for this tab, or forgets the token.
    pub(crate) fn set_token(self, token: Option<Token>) {
        if let Some(storage) = storage() {
            // A browser that refuses the storage keeps the token for this page load only.
            let _ = match &token {
                Some(token) => storage.set_item(TOKEN_KEY, token.expose()),
                None => storage.remove_item(TOKEN_KEY),
            };
        }
        self.token_wanted.set(false);
        self.token.set(token);
    }

    /// Sends `request` with the token and reads the answer. An answer that says the token is
    /// missing or wrong says so in words, and the pages stop asking until the token changes.
    pub(crate) async fn call<T: DeserializeOwned>(self, request: Request) -> Result<T, Failure> {
        let token = self.token.get_untracked();
        let request = request.with_token(token.as_ref());
        let result = match send(&request).await {
            Ok(response) => request.answer(&response),
            Err(failure) => Err(failure),
        };
        if let Err(failure) = &result
            && failure.is_unauthorized()
        {
            self.token_wanted.set(true);
        }
        result
    }
}
