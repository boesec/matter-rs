//! Carries a request of `matter-rs-ui-core` to the management API with `fetch`.

use matter_rs_ui_core::api::{Failure, Request, Response};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Headers, RequestCache, RequestInit};

/// Why a request got no answer. Never contains anything of the request: the browser's error
/// for a failed `fetch` says nothing useful, and a header value must not end up in a message.
fn no_answer(_error: JsValue) -> Failure {
    Failure::unreachable("the request failed; is the service running and reachable?")
}

/// Sends `request` to the server the page was loaded from and returns its answer.
///
/// The path is resolved against the page's address, so that the UI also works behind a proxy
/// that serves it below a path prefix.
pub(crate) async fn send(request: &Request) -> Result<Response, Failure> {
    let init = RequestInit::new();
    init.set_method(request.method.name());
    init.set_cache(RequestCache::NoStore);
    let headers = Headers::new().map_err(no_answer)?;
    for (name, value) in request.headers() {
        headers.set(name, &value).map_err(no_answer)?;
    }
    init.set_headers(&headers);
    if let Some(body) = &request.body {
        init.set_body(&JsValue::from_str(body));
    }
    let path = request.path.trim_start_matches('/');
    let outgoing = web_sys::Request::new_with_str_and_init(path, &init).map_err(no_answer)?;
    let window = web_sys::window()
        .ok_or_else(|| Failure::unreachable("the page has no window to send requests from"))?;
    let answer = JsFuture::from(window.fetch_with_request(&outgoing))
        .await
        .map_err(no_answer)?;
    let answer: web_sys::Response = answer.dyn_into().map_err(no_answer)?;
    let status = answer.status();
    let body = JsFuture::from(answer.text().map_err(no_answer)?)
        .await
        .map_err(no_answer)?
        .as_string()
        .unwrap_or_default();
    Ok(Response { status, body })
}
