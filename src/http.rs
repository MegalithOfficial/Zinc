use zed_extension_api::http_client::{HttpMethod, HttpRequest, RedirectPolicy};

pub fn fetch_bytes(url: &str) -> Result<Vec<u8>, String> {
    let request = HttpRequest {
        method: HttpMethod::Get,
        url: url.to_string(),
        headers: vec![],
        body: None,
        redirect_policy: RedirectPolicy::FollowAll,
    };
    let response = request.fetch()?;
    Ok(response.body)
}

pub fn fetch_text(url: &str) -> Result<String, String> {
    let bytes = fetch_bytes(url)?;
    String::from_utf8(bytes).map_err(|e| format!("invalid utf-8 response: {e}"))
}

pub fn fetch_json<T: serde::de::DeserializeOwned>(url: &str) -> Result<T, String> {
    let text = fetch_text(url)?;
    serde_json::from_str(&text).map_err(|e| format!("invalid json: {e}"))
}
