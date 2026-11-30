//! REQ: DNS-020, NFR-004 — the PROXY protocol v2 reader (`wayline_net::proxy::read_source` and
//! `read_header`), which reads the first bytes of every connection on a listener with
//! `proxy_protocol = true`, before TLS. The input is the connection's bytes, read from a slice in a
//! current-thread runtime. Whatever they are, the reader never panics, and it never reads past the
//! header: a header it accepts starts with the signature and version 2 and is read exactly to the
//! length it states. `read_header` says what `read_source` says, without the kind; and a client
//! address it returns reads back the same from the header this crate writes for it.
#![no_main]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use wayline_net::proxy::{SIGNATURE, Source, encode, read_header, read_source};
use tokio::runtime::{Builder, Runtime};

fn rt() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        Builder::new_current_thread()
            .build()
            .expect("a current-thread runtime")
    })
}

fuzz_target!(|data: &[u8]| {
    let (source, left) = rt().block_on(async {
        let mut r = data;
        let source = read_source(&mut r).await;
        (source, r.len())
    });
    let header = rt().block_on(async { read_header(&mut &data[..]).await });
    match (&source, &header) {
        (Ok(Source::Client(a)), Ok(Some(b))) => assert_eq!(a, b),
        (Ok(Source::NoAddress(_)), Ok(None)) | (Err(_), Err(_)) => {}
        _ => panic!("read_header and read_source disagree: {source:?}, {header:?}"),
    }
    let Ok(source) = source else {
        return;
    };
    assert_eq!(data[..12], SIGNATURE);
    assert_eq!(data[12] >> 4, 2, "version 2");
    let len = usize::from(u16::from_be_bytes([data[14], data[15]]));
    assert_eq!(
        data.len() - left,
        16 + len,
        "read to the header's end, never past it"
    );
    if let Source::Client(src) = source {
        let dst = match src.ip() {
            IpAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            IpAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
        };
        let again = rt().block_on(async { read_source(&mut &encode(src, dst)[..]).await });
        assert_eq!(again.ok(), Some(Source::Client(src)));
    }
});
