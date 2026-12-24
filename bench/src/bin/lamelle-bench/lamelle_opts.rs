//! `run --os`, `--tuning` and `--disk-cache` for lamelle: its store, local-file and
//! tuning settings, set on the bench's engine builder.

use std::{path::Path, time::Duration};

use lamelle::{
    ByteSize, DiskCache, EngineBuilder, LocalOptions, StoreOptions,
    tuning::{DecodeOn, RegionDecode, Tuning},
};

/// The settings of lamelle's engine a run asks for.
#[derive(Clone, Debug, PartialEq)]
pub struct LamelleSettings {
    pub store: StoreOptions,
    pub local: LocalOptions,
    pub tuning: Tuning,
}

impl LamelleSettings {
    /// From `--os key=value` (store and local files), `--tuning key=value` and `--disk-cache
    /// DIR`. A key lamelle has no setting for is an error, so a run never measures
    /// defaults it was asked to change.
    pub fn parse(
        os: &[String],
        tuning: &[String],
        disk_cache: Option<&Path>,
    ) -> Result<LamelleSettings, String> {
        let mut s = LamelleSettings {
            store: StoreOptions::default(),
            local: LocalOptions::default(),
            tuning: Tuning::default(),
        };
        if let Some(dir) = disk_cache {
            s.store.disk_cache = Some(DiskCache::new(dir));
        }
        for kv in os {
            let (k, v) = split(kv, "--os")?;
            let num = || number(kv, v);
            match k {
                "io_threads" => s.store.io_threads = num()? as usize,
                "max_requests" => s.store.max_requests = num()? as usize,
                "max_requests_per_backend" => s.store.max_requests_per_backend = num()? as usize,
                "request_timeout_ms" => s.store.request_timeout = Duration::from_millis(num()?),
                "max_retries" => s.store.max_retries = num()? as usize,
                "retry_timeout_ms" => s.store.retry_timeout = Duration::from_millis(num()?),
                "max_clients" => s.store.max_clients = num()? as usize,
                "max_listed" => s.store.max_listed = num()? as usize,
                "block_cache_bytes" => s.store.block_cache_bytes = ByteSize::bytes(num()?),
                "max_block_bytes" => s.store.max_block_bytes = ByteSize::bytes(num()?),
                "hedge" => s.store.hedge = flag(kv, v)?,
                "readahead" => s.store.readahead = ByteSize::bytes(num()?),
                "open_traces" => s.store.open_traces = Some(v.into()),
                "disk_cache_bytes" => {
                    let Some(dc) = s.store.disk_cache.take() else {
                        return Err(format!("--os {kv}: needs --disk-cache DIR"));
                    };
                    s.store.disk_cache = Some(dc.max_bytes(ByteSize::bytes(num()?)));
                }
                "local_mmap" => s.local.mmap = flag(kv, v)?,
                _ => return Err(format!("--os {k}: not a setting of lamelle")),
            }
        }
        for kv in tuning {
            let (k, v) = split(kv, "--tuning")?;
            match k {
                "fan_out" => s.tuning.fan_out = flag(kv, v)?,
                "look_ahead" => s.tuning.look_ahead = flag(kv, v)?,
                "recycle" => s.tuning.recycle = flag(kv, v)?,
                "band_bytes" => s.tuning.band_bytes = number(kv, v)?,
                "decode_on" => {
                    s.tuning.decode_on = match v {
                        "auto" => DecodeOn::Auto,
                        "pool" => DecodeOn::Pool,
                        "caller" => DecodeOn::Caller,
                        _ => return Err(format!("--tuning {kv}: auto, pool or caller")),
                    }
                }
                "region_decode" => {
                    s.tuning.region_decode = match v {
                        "off" => RegionDecode::Off,
                        "large" => RegionDecode::Large,
                        "always" => RegionDecode::Always,
                        _ => return Err(format!("--tuning {kv}: off, large or always")),
                    }
                }
                _ => return Err(format!("--tuning {k}: not a switch of lamelle")),
            }
        }
        Ok(s)
    }

    /// `b` with these settings.
    pub fn apply(self, b: EngineBuilder) -> EngineBuilder {
        b.store(self.store).local(self.local).tuning(self.tuning)
    }
}

fn split<'a>(kv: &'a str, opt: &str) -> Result<(&'a str, &'a str), String> {
    kv.split_once('=')
        .ok_or_else(|| format!("{opt} {kv}: key=value"))
}

fn number(kv: &str, v: &str) -> Result<u64, String> {
    v.parse().map_err(|_| format!("{kv}: not a number"))
}

fn flag(kv: &str, v: &str) -> Result<bool, String> {
    match v {
        "true" | "on" | "1" => Ok(true),
        "false" | "off" | "0" => Ok(false),
        _ => Err(format!("{kv}: true or false")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn every_key_reaches_its_setting() {
        let os = strings(&[
            "io_threads=2",
            "max_requests=16",
            "max_requests_per_backend=8",
            "request_timeout_ms=5000",
            "max_retries=1",
            "retry_timeout_ms=2000",
            "max_clients=4",
            "max_listed=100",
            "block_cache_bytes=1048576",
            "hedge=off",
            "readahead=36700160",
            "open_traces=/x/traces",
            "disk_cache_bytes=4096",
            "local_mmap=off",
        ]);
        let tuning = strings(&[
            "fan_out=off",
            "recycle=0",
            "band_bytes=65536",
            "decode_on=pool",
            "region_decode=off",
            "look_ahead=off",
        ]);
        let s = LamelleSettings::parse(&os, &tuning, Some(Path::new("/x/dc"))).unwrap();
        let st = &s.store;
        assert_eq!(
            (st.io_threads, st.max_requests, st.max_requests_per_backend),
            (2, 16, 8)
        );
        assert_eq!(st.request_timeout, Duration::from_secs(5));
        assert_eq!(
            (st.max_retries, st.retry_timeout),
            (1, Duration::from_secs(2))
        );
        assert_eq!(
            (st.max_clients, st.block_cache_bytes),
            (4, ByteSize::mib(1))
        );
        assert_eq!(st.max_listed, 100);
        assert!(!st.hedge);
        assert_eq!(st.readahead, ByteSize::mib(35));
        assert_eq!(st.open_traces.as_deref(), Some(Path::new("/x/traces")));
        assert_eq!(
            st.disk_cache,
            Some(DiskCache::new("/x/dc").max_bytes(ByteSize::kib(4)))
        );
        assert!(!s.local.mmap);
        assert_eq!(
            s.tuning,
            Tuning {
                fan_out: false,
                decode_on: DecodeOn::Pool,
                band_bytes: 65536,
                recycle: false,
                region_decode: RegionDecode::Off,
                look_ahead: false,
            }
        );
    }

    #[test]
    fn defaults_without_options_and_unknown_keys_refused() {
        let s = LamelleSettings::parse(&[], &[], None).unwrap();
        assert_eq!(s.store, StoreOptions::default());
        assert_eq!(s.local, LocalOptions::default());
        assert_eq!(s.tuning, Tuning::default());
        // readahead profiles are not settings of lamelle
        for bad in [
            "merge_queued=false",
            "block_bytes=65536",
            "hedge=maybe",
            "io_threads",
        ] {
            assert!(
                LamelleSettings::parse(&strings(&[bad]), &[], None).is_err(),
                "{bad}"
            );
        }
        assert!(LamelleSettings::parse(&strings(&["disk_cache_bytes=1"]), &[], None).is_err());
        assert!(LamelleSettings::parse(&[], &strings(&["decode_on=gpu"]), None).is_err());
        assert!(LamelleSettings::parse(&[], &strings(&["region_decode=some"]), None).is_err());
    }
}
