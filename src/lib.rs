use worker::{
    event, Context, Env, Fetch, Headers, Method, Request, RequestInit, Response, Result, Url,
};

#[event(fetch)]
async fn fetch(req: Request, _env: Env, _ctx: Context) -> Result<Response> {
    let proxy_origin = match proxy_origin(&req) {
        Ok(origin) => origin,
        Err(response) => return no_cache_response_result(response),
    };
    let target = match target_url(&req, &proxy_origin) {
        Ok(url) => url,
        Err(response) => return no_cache_response_result(response),
    };

    let outbound = build_outbound_request(&req, target.as_str())?;
    let response = Fetch::Request(outbound).send().await?;

    if response.status_code() < 400 && is_m3u8_response(&response, &target) {
        return rewrite_m3u8_response(response, &target, &proxy_origin).await;
    }

    with_no_cache_headers(response)
}

fn proxy_origin(req: &Request) -> std::result::Result<String, Result<Response>> {
    let incoming_url = req
        .url()
        .map_err(|err| Response::error(format!("Invalid request URL: {err}"), 400))?;

    Ok(incoming_url.origin().ascii_serialization())
}

fn target_url(req: &Request, proxy_origin: &str) -> std::result::Result<Url, Result<Response>> {
    let incoming_url = req
        .url()
        .map_err(|err| Response::error(format!("Invalid request URL: {err}"), 400))?;
    let mut target = incoming_url.path().trim_start_matches('/').to_string();

    if target.is_empty() {
        return Err(Response::error(
            "Usage: /https://example.com/path?query=value",
            400,
        ));
    }

    if !target.starts_with("https://") && !target.starts_with("http://") {
        return Err(Response::error(
            "Target URL must start with http:// or https://",
            400,
        ));
    }

    if let Some(query) = incoming_url.query() {
        target.push(if target.contains('?') { '&' } else { '?' });
        target.push_str(query);
    }

    let target = Url::parse(&target)
        .map_err(|err| Response::error(format!("Invalid target URL: {err}"), 400))?;

    unproxy_target_url(target, proxy_origin)
        .ok_or_else(|| Response::error("Invalid nested proxy target URL", 400))
}

fn unproxy_target_url(mut target: Url, proxy_origin: &str) -> Option<Url> {
    while target.origin().ascii_serialization() == proxy_origin {
        let mut nested = target.path().trim_start_matches('/').to_string();

        if !nested.starts_with("https://") && !nested.starts_with("http://") {
            break;
        }

        if let Some(query) = target.query() {
            nested.push(if nested.contains('?') { '&' } else { '?' });
            nested.push_str(query);
        }

        target = Url::parse(&nested).ok()?;
    }

    Some(target)
}

fn build_outbound_request(req: &Request, target: &str) -> Result<Request> {
    let mut init = RequestInit::new();
    init.with_method(req.method());
    init.with_headers(proxy_headers(req.headers())?);

    if !matches!(req.method(), Method::Get | Method::Head) {
        if let Some(body) = req.inner().body() {
            init.with_body(Some(body.into()));
        }
    }

    Request::new_with_init(target, &init)
}

fn proxy_headers(headers: &Headers) -> Result<Headers> {
    let proxied = headers.clone();

    for name in [
        "host",
        "connection",
        "content-length",
        "cf-connecting-ip",
        "cf-ipcountry",
        "cf-ray",
        "cf-visitor",
        "x-forwarded-for",
        "x-forwarded-proto",
    ] {
        let _ = proxied.delete(name);
    }

    Ok(proxied)
}

fn is_m3u8_response(response: &Response, target: &Url) -> bool {
    let content_type = response
        .headers()
        .get("content-type")
        .ok()
        .flatten()
        .unwrap_or_default()
        .to_ascii_lowercase();

    content_type.contains("mpegurl")
        || content_type.contains("m3u8")
        || target.path().ends_with(".m3u8")
}

async fn rewrite_m3u8_response(
    mut response: Response,
    target: &Url,
    proxy_origin: &str,
) -> Result<Response> {
    let status = response.status_code();
    let headers = response.headers().clone();
    let playlist = response.text().await?;
    let rewritten = rewrite_m3u8_playlist(&playlist, target, proxy_origin);

    headers.set(
        "content-type",
        "application/vnd.apple.mpegurl; charset=utf-8",
    )?;
    headers.set("access-control-allow-origin", "*")?;
    set_no_cache_headers(&headers)?;
    let _ = headers.delete("content-length");
    let _ = headers.delete("content-encoding");

    Response::ok(rewritten).map(|response| response.with_status(status).with_headers(headers))
}

fn no_cache_response_result(response: Result<Response>) -> Result<Response> {
    response.and_then(with_no_cache_headers)
}

fn with_no_cache_headers(response: Response) -> Result<Response> {
    let headers = response.headers().clone();
    set_no_cache_headers(&headers)?;
    Ok(response.with_headers(headers))
}

fn set_no_cache_headers(headers: &Headers) -> Result<()> {
    headers.set("cache-control", "no-cache")?;
    headers.set("pragma", "no-cache")
}

fn rewrite_m3u8_playlist(playlist: &str, base: &Url, proxy_origin: &str) -> String {
    playlist
        .lines()
        .map(|line| rewrite_m3u8_line(line, base, proxy_origin))
        .collect::<Vec<_>>()
        .join("\n")
}

fn rewrite_m3u8_line(line: &str, base: &Url, proxy_origin: &str) -> String {
    let trimmed = line.trim();

    if trimmed.is_empty() {
        return line.to_string();
    }

    if !trimmed.starts_with('#') {
        return rewrite_hls_uri(trimmed, base, proxy_origin).unwrap_or_else(|| line.to_string());
    }

    rewrite_uri_attributes(line, base, proxy_origin)
}

fn rewrite_uri_attributes(line: &str, base: &Url, proxy_origin: &str) -> String {
    let mut rewritten = String::with_capacity(line.len());
    let mut index = 0;

    while let Some(relative_index) = find_uri_attribute(&line[index..]) {
        let attribute_start = index + relative_index;
        let value_start = attribute_start + "URI=".len();

        rewritten.push_str(&line[index..value_start]);

        if value_start >= line.len() {
            index = value_start;
            break;
        }

        let first = line.as_bytes()[value_start] as char;

        if first == '"' || first == '\'' {
            let value_content_start = value_start + 1;
            let Some(value_len) = line[value_content_start..].find(first) else {
                rewritten.push_str(&line[value_start..]);
                index = line.len();
                break;
            };

            let value_end = value_content_start + value_len;
            let value = &line[value_content_start..value_end];
            rewritten.push(first);
            rewritten.push_str(
                &rewrite_hls_uri(value, base, proxy_origin).unwrap_or_else(|| value.to_string()),
            );
            rewritten.push(first);
            index = value_end + 1;
        } else {
            let value_end = line[value_start..]
                .find(',')
                .map(|offset| value_start + offset)
                .unwrap_or(line.len());
            let value = &line[value_start..value_end];
            rewritten.push_str(
                &rewrite_hls_uri(value, base, proxy_origin).unwrap_or_else(|| value.to_string()),
            );
            index = value_end;
        }
    }

    rewritten.push_str(&line[index..]);
    rewritten
}

fn find_uri_attribute(input: &str) -> Option<usize> {
    let upper = input.to_ascii_uppercase();
    let mut offset = 0;

    while let Some(index) = upper[offset..].find("URI=") {
        let absolute_index = offset + index;
        let is_attribute_start = absolute_index == 0
            || matches!(
                input.as_bytes()[absolute_index - 1],
                b':' | b',' | b' ' | b'\t'
            );

        if is_attribute_start {
            return Some(absolute_index);
        }

        offset = absolute_index + "URI=".len();
    }

    None
}

fn rewrite_hls_uri(value: &str, base: &Url, proxy_origin: &str) -> Option<String> {
    if value.is_empty()
        || value.starts_with("data:")
        || value.starts_with(&format!("{proxy_origin}/http://"))
        || value.starts_with(&format!("{proxy_origin}/https://"))
    {
        return None;
    }

    let resolved = if value.starts_with("http://") || value.starts_with("https://") {
        Url::parse(value).ok()?
    } else {
        base.join(value).ok()?
    };

    Some(format!("{proxy_origin}/{resolved}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_master_playlist_uris() {
        let base = Url::parse("https://origin.example/live/master.m3u8?session=abc").unwrap();
        let proxy_origin = "https://proxy.example";
        let playlist = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="audio",URI="/v1/audio.m3u8?session=abc"
#EXT-X-STREAM-INF:BANDWIDTH=896000
/v1/video.m3u8?session=abc"#;

        let rewritten = rewrite_m3u8_playlist(playlist, &base, proxy_origin);

        assert!(rewritten.contains(
            r#"URI="https://proxy.example/https://origin.example/v1/audio.m3u8?session=abc""#
        ));
        assert!(rewritten
            .contains("https://proxy.example/https://origin.example/v1/video.m3u8?session=abc"));
    }

    #[test]
    fn rewrites_relative_segment_uris() {
        let base = Url::parse("https://origin.example/live/720p/chunklist.m3u8").unwrap();
        let proxy_origin = "https://proxy.example";
        let playlist = r#"#EXTM3U
#EXT-X-MAP:URI="init.mp4"
#EXTINF:2.000,
segment_001.m4s"#;

        let rewritten = rewrite_m3u8_playlist(playlist, &base, proxy_origin);

        assert!(rewritten
            .contains(r#"URI="https://proxy.example/https://origin.example/live/720p/init.mp4""#));
        assert!(rewritten
            .contains("https://proxy.example/https://origin.example/live/720p/segment_001.m4s"));
    }

    #[test]
    fn rewrites_audio_llhls_playlist_uris() {
        let base = Url::parse("https://origin.example/live/audio/chunklist.m3u8").unwrap();
        let proxy_origin = "https://proxy.example";
        let playlist = r#"#EXTM3U
#EXT-X-MAP:URI='init.mp4'
#EXT-X-PART:DURATION=0.333,uri="part_001.m4s",INDEPENDENT=YES
#EXT-X-PRELOAD-HINT:TYPE=PART,URI=part_002.m4s
#EXTINF:2.000,
audio_001.aac"#;

        let rewritten = rewrite_m3u8_playlist(playlist, &base, proxy_origin);

        assert!(rewritten
            .contains(r#"URI='https://proxy.example/https://origin.example/live/audio/init.mp4'"#));
        assert!(rewritten.contains(
            r#"uri="https://proxy.example/https://origin.example/live/audio/part_001.m4s""#
        ));
        assert!(rewritten
            .contains("URI=https://proxy.example/https://origin.example/live/audio/part_002.m4s"));
        assert!(rewritten
            .contains("https://proxy.example/https://origin.example/live/audio/audio_001.aac"));
    }

    #[test]
    fn unwraps_nested_proxy_target_urls() {
        let proxy_origin = "https://proxy.example";
        let target = Url::parse(
            "https://proxy.example/https://proxy.example/https://origin.example/live/chunklist.m3u8?session=abc",
        )
        .unwrap();

        let unproxied = unproxy_target_url(target, proxy_origin).unwrap();

        assert_eq!(
            unproxied.as_str(),
            "https://origin.example/live/chunklist.m3u8?session=abc"
        );
    }

    #[test]
    fn leaves_data_and_existing_proxy_uris_unchanged() {
        let base = Url::parse("https://origin.example/live/chunklist.m3u8").unwrap();
        let proxy_origin = "https://proxy.example";

        assert_eq!(
            rewrite_hls_uri("data:text/plain,abc", &base, proxy_origin),
            None
        );
        assert_eq!(
            rewrite_hls_uri(
                "https://proxy.example/https://origin.example/live/a.m4s",
                &base,
                proxy_origin
            ),
            None
        );
    }
}
