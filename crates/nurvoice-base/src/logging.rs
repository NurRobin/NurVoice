//! The default log filter of every NurVoice binary.

/// Our own crates log at info; the noisy dependencies only when something is
/// wrong. `tracing=off` drops the span enter/exit lines that the tracing-to-log
/// bridge emits under the target `tracing::span` (iroh's probes and actors).
/// `RUST_LOG` replaces the whole string.
pub const DEFAULT_FILTER: &str = "info,\
iroh=warn,iroh_base=warn,iroh_relay=warn,iroh_dns=warn,iroh_metrics=warn,\
noq=warn,noq_proto=warn,noq_udp=warn,n0_future=warn,n0_watcher=warn,n0_dns_resolver=warn,\
quinn=warn,quinn_proto=warn,quinn_udp=warn,\
rustls=warn,hyper=warn,hyper_util=warn,hyper_rustls=warn,h2=warn,reqwest=warn,\
mdns_sd=warn,netwatch=warn,portmapper=warn,zbus=warn,zbus_names=warn,zvariant=warn,symphonia=warn,\
symphonia_core=warn,symphonia_codec_aac=warn,symphonia_metadata=warn,\
transcribe_rs=warn,whisper_rs=warn,ort=warn,tracing=off";

#[cfg(test)]
mod tests {
    use super::DEFAULT_FILTER;

    #[test]
    fn filter_has_no_empty_or_duplicate_directives() {
        let mut seen = std::collections::HashSet::new();
        for d in DEFAULT_FILTER.split(',') {
            assert!(!d.is_empty());
            assert!(seen.insert(d.split('=').next().unwrap()), "{d} twice");
        }
    }
}
