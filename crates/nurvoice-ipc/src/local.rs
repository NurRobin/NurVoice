//! One HTTP call per connection on the owner's socket. The first line tells
//! it from the JSON clients, also on the Windows pipe.
use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};

pub trait LocalApi: Send + Sync + 'static {
    fn local(&self, method: &str, path: &str, body: &[u8]) -> (u16, Value);
}

pub(crate) fn serve(
    first: &str,
    reader: &mut impl BufRead,
    mut out: impl Write,
    api: &dyn LocalApi,
) {
    let (status, json) =
        request(first, reader, api).unwrap_or_else(|| (400, json!({"error":{"code":"bad_request","message":"invalid request"}})));
    let body = json.to_string();
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let _ = write!(
        out,
        "HTTP/1.1 {status} {reason}\r\nConnection: close\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
}

fn request(first: &str, reader: &mut impl BufRead, api: &dyn LocalApi) -> Option<(u16, Value)> {
    let mut head = first.as_bytes().to_vec();
    while !head.ends_with(b"\r\n\r\n") {
        let left = 16384usize.checked_sub(head.len())?;
        if reader.take(left as u64).read_until(b'\n', &mut head).ok()? == 0 {
            return None;
        }
    }
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut req = httparse::Request::new(&mut headers);
    if req.parse(&head).ok()? != httparse::Status::Complete(head.len()) {
        return None;
    }
    let mut size = None;
    let mut json = false;
    for h in req.headers.iter() {
        if h.name.eq_ignore_ascii_case("transfer-encoding") || h.name.eq_ignore_ascii_case("expect")
        {
            return None;
        }
        if h.name.eq_ignore_ascii_case("content-length") {
            if size.is_some() || !h.value.iter().all(u8::is_ascii_digit) {
                return None;
            }
            size = Some(std::str::from_utf8(h.value).ok()?.parse::<usize>().ok()?);
        }
        if h.name.eq_ignore_ascii_case("content-type") {
            json = std::str::from_utf8(h.value)
                .ok()?
                .split(';')
                .next()?
                .trim()
                .eq_ignore_ascii_case("application/json");
        }
    }
    let size = size.unwrap_or(0);
    if size > 65536 || (size != 0 && !json) {
        return None;
    }
    let mut body = vec![0; size];
    reader.read_exact(&mut body).ok()?;
    Some(api.local(req.method?, req.path?, &body))
}
