//! ローカル安全境界（Host / Origin ヘッダ検証）

use axum::http::{HeaderMap, StatusCode};

/// Host ヘッダを検証する（DNS リバインディング対策）
///
/// 127.0.0.1 バインド前提のため、localhost:<port> または 127.0.0.1:<port> のみ許可する。
pub fn validate_host_header(headers: &HeaderMap, expected_port: u16) -> Result<(), StatusCode> {
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::FORBIDDEN)?;

    let expected_localhost = format!("localhost:{expected_port}");
    let expected_loopback = format!("127.0.0.1:{expected_port}");

    if host.eq_ignore_ascii_case(&expected_localhost) || host == expected_loopback {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

/// Origin ヘッダを検証する（ブラウザからの不正接続対策）
///
/// Origin ヘッダを持たない CLI / 一般の MCP クライアントは許可し、
/// Origin ヘッダが存在する場合のみ許可リストと照合する。
pub fn validate_origin_header(
    headers: &HeaderMap,
    allowed_origins: &[String],
) -> Result<(), StatusCode> {
    let Some(origin_val) = headers.get("origin") else {
        return Ok(());
    };

    let origin = origin_val.to_str().map_err(|_| StatusCode::FORBIDDEN)?;
    let is_allowed = allowed_origins
        .iter()
        .any(|allowed| origin.eq_ignore_ascii_case(allowed));

    if is_allowed {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn 許可された_hostとポートは通過し不一致は403になること() {
        let mut ok_headers = HeaderMap::new();
        ok_headers.insert("host", HeaderValue::from_static("127.0.0.1:18080"));
        assert!(validate_host_header(&ok_headers, 18080).is_ok());

        let mut ok_localhost = HeaderMap::new();
        ok_localhost.insert("host", HeaderValue::from_static("localhost:18080"));
        assert!(validate_host_header(&ok_localhost, 18080).is_ok());

        let mut bad_port = HeaderMap::new();
        bad_port.insert("host", HeaderValue::from_static("127.0.0.1:9999"));
        assert_eq!(validate_host_header(&bad_port, 18080), Err(StatusCode::FORBIDDEN));

        let mut evil_host = HeaderMap::new();
        evil_host.insert("host", HeaderValue::from_static("evil.example.com:18080"));
        assert_eq!(validate_host_header(&evil_host, 18080), Err(StatusCode::FORBIDDEN));
    }

    #[test]
    fn originなしは許可され不正な_originは403になること() {
        let allowed = vec![
            "http://localhost:18081".to_string(),
            "http://127.0.0.1:18081".to_string(),
        ];

        let no_origin = HeaderMap::new();
        assert!(validate_origin_header(&no_origin, &allowed).is_ok());

        let mut exact_origin = HeaderMap::new();
        exact_origin.insert("origin", HeaderValue::from_static("http://127.0.0.1:18081"));
        assert!(validate_origin_header(&exact_origin, &allowed).is_ok());

        let mut ok_localhost = HeaderMap::new();
        ok_localhost.insert("origin", HeaderValue::from_static("http://localhost:18081"));
        assert!(validate_origin_header(&ok_localhost, &allowed).is_ok());

        let mut other_port = HeaderMap::new();
        other_port.insert("origin", HeaderValue::from_static("http://localhost:3000"));
        assert_eq!(
            validate_origin_header(&other_port, &allowed),
            Err(StatusCode::FORBIDDEN)
        );

        let mut webview_origin = HeaderMap::new();
        webview_origin.insert("origin", HeaderValue::from_static("vscode-webview://abc123"));
        assert_eq!(
            validate_origin_header(&webview_origin, &allowed),
            Err(StatusCode::FORBIDDEN)
        );

        let mut bad_origin = HeaderMap::new();
        bad_origin.insert("origin", HeaderValue::from_static("https://evil.example.com"));
        assert_eq!(
            validate_origin_header(&bad_origin, &allowed),
            Err(StatusCode::FORBIDDEN)
        );

        let mut spoofed_origin = HeaderMap::new();
        spoofed_origin.insert("origin", HeaderValue::from_static("http://localhost.evil.com"));
        assert_eq!(
            validate_origin_header(&spoofed_origin, &allowed),
            Err(StatusCode::FORBIDDEN)
        );
    }
}
