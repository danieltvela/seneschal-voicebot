//! Bounded HTTP(S) downloader for `present_content type="remote_file"`.
//!
//! The worker may download a direct public media URL without delegating to an
//! external specialist. This is not an open proxy: only HTTP(S), no URL
//! credentials, resolved addresses must be publicly routable, redirects are
//! revalidated manually, and the response body is capped.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use reqwest::Url;
use reqwest::header::{CONTENT_LENGTH, CONTENT_TYPE, LOCATION};

const MAX_REDIRECTS: usize = 5;
const USER_AGENT: &str = "Seneschal/0.1 Presentation Board (local assistant)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedRemoteFile {
    pub bytes: Vec<u8>,
    pub mime_type: String,
}

pub async fn fetch_remote_file(
    raw_url: &str,
    max_bytes: usize,
) -> Result<FetchedRemoteFile, String> {
    fetch_remote_file_with_policy(raw_url, max_bytes, false).await
}

async fn fetch_remote_file_with_policy(
    raw_url: &str,
    max_bytes: usize,
    allow_local: bool,
) -> Result<FetchedRemoteFile, String> {
    let mut url = parse_remote_url(raw_url)?;

    for redirect_count in 0..=MAX_REDIRECTS {
        let resolved = resolve_url(&url, allow_local).await?;
        let client = build_client(&url, resolved)?;
        let response = client
            .get(url.clone())
            .send()
            .await
            .map_err(|error| format!("no se pudo descargar el archivo remoto: {error}"))?;
        let status = response.status();

        if status.is_redirection() {
            if redirect_count >= MAX_REDIRECTS {
                return Err("demasiadas redirecciones al descargar el archivo remoto".to_string());
            }
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| "la redirección remota no incluye Location".to_string())?;
            url = url
                .join(location)
                .map_err(|_| "la redirección remota no es una URL válida".to_string())?;
            url = parse_remote_url(url.as_str())?;
            continue;
        }

        if !status.is_success() {
            return Err(format!(
                "el servidor remoto respondió HTTP {} al descargar el archivo",
                status.as_u16()
            ));
        }

        let header_mime = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| {
                value
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
            })
            .filter(|mime| {
                mime.len() <= 128
                    && mime.contains('/')
                    && mime.bytes().all(|b| b.is_ascii_graphic())
            });
        let path_mime = mime_guess::from_path(url.path())
            .first_raw()
            .map(str::to_ascii_lowercase);
        let mime_type = header_mime
            .filter(|mime| mime != "application/octet-stream")
            .or(path_mime)
            .unwrap_or_else(|| "application/octet-stream".to_string());

        if let Some(length) = response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            && length > max_bytes as u64
        {
            return Err(format!(
                "el archivo remoto pesa {length} bytes y supera el máximo de {max_bytes} bytes"
            ));
        }

        let mut response = response;
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| format!("se cortó la descarga del archivo remoto: {error}"))?
        {
            if bytes.len().saturating_add(chunk.len()) > max_bytes {
                return Err(format!(
                    "el archivo remoto supera el máximo de {max_bytes} bytes"
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.is_empty() {
            return Err("el archivo remoto está vacío".to_string());
        }
        return Ok(FetchedRemoteFile { bytes, mime_type });
    }

    Err("demasiadas redirecciones al descargar el archivo remoto".to_string())
}

fn parse_remote_url(raw_url: &str) -> Result<Url, String> {
    let url = Url::parse(raw_url.trim()).map_err(|_| "URL remota inválida".to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("solo se admiten URLs remotas http:// o https://".to_string());
    }
    if url.host_str().is_none() {
        return Err("la URL remota debe incluir un host".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("la URL remota no puede incluir credenciales".to_string());
    }
    Ok(url)
}

async fn resolve_url(url: &Url, allow_local: bool) -> Result<Vec<SocketAddr>, String> {
    let host = url
        .host_str()
        .ok_or_else(|| "la URL remota debe incluir un host".to_string())?;
    let port = url
        .port_or_known_default()
        .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
    let mut addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|error| format!("no se pudo resolver el host remoto '{host}': {error}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("el host remoto '{host}' no tiene direcciones"));
    }
    if !allow_local
        && (host.eq_ignore_ascii_case("localhost")
            || addrs.iter().any(|addr| !is_public_ip(addr.ip())))
    {
        return Err(
            "la URL remota apunta a localhost o a una dirección privada/no pública; bloqueada"
                .to_string(),
        );
    }
    // Prefer IPv4 to avoid choosing an unreachable IPv6 first on dual-stack
    // hosts; pin the validated address into reqwest below.
    addrs.sort_by_key(|addr| addr.is_ipv6());
    Ok(addrs)
}

fn build_client(url: &Url, resolved: Vec<SocketAddr>) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(45))
        .user_agent(USER_AGENT);
    let host = url.host_str().unwrap_or_default();
    if host.parse::<IpAddr>().is_err()
        && let Some(addr) = resolved.first()
    {
        builder = builder.resolve(host, *addr);
    }
    builder
        .build()
        .map_err(|error| format!("no se pudo preparar la descarga remota: {error}"))
}

/// Reject loopback, private, link-local, carrier-grade NAT, documentation,
/// multicast, unspecified and reserved ranges. IPv4-mapped IPv6 is unwrapped.
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(addr) => is_public_ipv4(addr),
        IpAddr::V6(addr) => {
            if let Some(mapped) = addr.to_ipv4_mapped() {
                return is_public_ipv4(mapped);
            }
            is_public_ipv6(addr)
        }
    }
}

fn is_public_ipv4(addr: Ipv4Addr) -> bool {
    let octets = addr.octets();
    let documentation = octets[0] == 192 && octets[1] == 0 && octets[2] == 2
        || octets[0] == 198
            && (octets[1] == 51 && octets[2] == 100 || octets[1] == 18 || octets[1] == 19)
        || octets[0] == 203 && octets[1] == 0 && octets[2] == 113;
    let cgnat = octets[0] == 100 && (64..=127).contains(&octets[1]);
    let zero = octets[0] == 0;
    let benchmark = octets[0] == 198 && (octets[1] == 18 || octets[1] == 19);
    !(addr.is_private()
        || addr.is_loopback()
        || addr.is_link_local()
        || addr.is_broadcast()
        || addr.is_multicast()
        || addr.is_unspecified()
        || addr.is_documentation()
        || documentation
        || cgnat
        || zero
        || benchmark)
}

fn is_public_ipv6(addr: Ipv6Addr) -> bool {
    let segments = addr.segments();
    let unique_local = (segments[0] & 0xfe00) == 0xfc00;
    let link_local = (segments[0] & 0xffc0) == 0xfe80;
    let documentation = segments[0] == 0x2001 && segments[1] == 0x0db8;
    let multicast = addr.is_multicast();
    let loopback = addr.is_loopback();
    let unspecified = addr.is_unspecified();
    // Reject IPv4-compatible addresses such as ::127.0.0.1.
    let ipv4_compatible = segments[0..6] == [0, 0, 0, 0, 0, 0] && segments[6] != 0;
    !(unique_local
        || link_local
        || documentation
        || multicast
        || loopback
        || unspecified
        || ipv4_compatible)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn filters_private_and_reserved_addresses() {
        for blocked in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "224.0.0.1",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(!is_public_ip(ip), "{blocked} should be blocked");
        }
        for allowed in [
            "93.184.216.34",
            "8.8.8.8",
            "2606:2800:220:1:248:1893:25c8:1946",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(is_public_ip(ip), "{allowed} should be public");
        }
    }

    #[test]
    fn url_validation_rejects_non_http_and_credentials() {
        for bad in [
            "file:///etc/passwd",
            "ftp://example.com/a.jpg",
            "https://user:pass@example.com/a.jpg",
            "not a url",
        ] {
            assert!(parse_remote_url(bad).is_err(), "{bad} should be rejected");
        }
        let ok = parse_remote_url("https://upload.wikimedia.org/a.jpg").unwrap();
        assert_eq!(ok.scheme(), "https");
    }

    #[tokio::test]
    async fn blocks_loopback_before_connecting() {
        let error = fetch_remote_file("http://127.0.0.1:9/photo.jpg", 1024)
            .await
            .unwrap_err();
        assert!(error.contains("privada"), "{error}");
    }

    #[tokio::test]
    async fn downloads_bounded_bytes_and_uses_server_mime() {
        let server = MockServer::start().await;
        let payload = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4];
        Mock::given(method("GET"))
            .and(path("/photo"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(payload.clone())
                    .append_header("content-type", "image/png"),
            )
            .mount(&server)
            .await;
        let url = format!("{}/photo", server.uri());
        let fetched = fetch_remote_file_with_policy(&url, 100, true)
            .await
            .unwrap();
        assert_eq!(fetched.bytes, payload);
        assert_eq!(fetched.mime_type, "image/png");

        let too_big = fetch_remote_file_with_policy(&url, 4, true)
            .await
            .unwrap_err();
        assert!(too_big.contains("supera"), "{too_big}");
    }

    #[tokio::test]
    async fn redirect_targets_are_revalidated() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/redirect"))
            .respond_with(
                ResponseTemplate::new(302).append_header("location", "file:///etc/passwd"),
            )
            .mount(&server)
            .await;
        let url = format!("{}/redirect", server.uri());
        let error = fetch_remote_file_with_policy(&url, 100, true)
            .await
            .unwrap_err();
        assert!(error.contains("http://"), "{error}");
    }
}
