#[path = "b38/paged.rs"]
mod rows;
use sedravasql_native_engine::NativeEntry;
use std::{env, path::Path, time::Instant};
fn synthetic(i: u64, size: usize) -> NativeEntry {
    NativeEntry {
        namespace: format!("table{:03}", i / 100_000),
        key: format!("k{:010}", i),
        revision: 1 + i % 11,
        value: if i % 17 == 0 {
            None
        } else {
            Some(format!("{i:010}").repeat(size.div_ceil(10))[..size].to_owned())
        },
    }
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<_> = env::args().collect();
    if a.len() != 5 {
        return Err("usage: b38b_rows build|read FILE COUNT VALUE_BYTES".into());
    }
    let p = Path::new(&a[2]);
    let count: u64 = a[3].parse()?;
    let size: usize = a[4].parse()?;
    if count == 0 || size == 0 || size > 65536 {
        return Err("invalid benchmark dimensions".into());
    }
    let t = Instant::now();
    match a[1].as_str() {
        "build" => {
            rows::build(p, count, (0..count).map(|i| synthetic(i, size)))?;
            println!(
                "build count={count} bytes={} elapsed_ms={:.3}",
                p.metadata()?.len(),
                t.elapsed().as_secs_f64() * 1000.0
            );
        }
        "read" => {
            let cache = env::var("B38_CACHE")
                .ok()
                .map(|s| s.parse::<usize>())
                .transpose()?;
            let positional = env::var("B38_POSITIONAL").as_deref() == Ok("1");
            let profiling = env::var("B38_PROFILE").as_deref() == Ok("1");
            let mut reader = if cache.is_none() && !positional && !profiling {
                rows::Reader::open(p)?
            } else {
                rows::Reader::open_config(p, cache.unwrap_or(32), positional, profiling)?
            };
            let open = t.elapsed();
            let mut samples = Vec::new();
            for j in 0..1024u64 {
                let i = (j * 104729) % count;
                let expected = synthetic(i, size);
                let t = Instant::now();
                assert_eq!(
                    reader.get(&expected.namespace, &expected.key)?,
                    Some(expected)
                );
                samples.push(t.elapsed().as_nanos());
            }
            if profiling {
                let t = reader.profile();
                eprintln!("profile metadata_ns={} page_io_ns={} page_decode_ns={} payload_ns={} point_total_ns={}",t[0],t[1],t[2],t[3],samples.iter().sum::<u128>());
            }
            assert!(reader.get("zz", "missing")?.is_none());
            let last = count.min(256);
            assert_eq!(
                reader.range("table000", "k0000000000", "k0000100000", last as usize)?,
                (0..last).map(|i| synthetic(i, size)).collect::<Vec<_>>()
            );
            samples.sort_unstable();
            let (r, b) = reader.metrics();
            println!("read count={count} bytes={} open_ms={:.3} point_median_us={:.3} point_p95_us={:.3} pages_read={r} cache_hits={} index_pages={} logical_bytes_read={b} queries=1026",p.metadata()?.len(),open.as_secs_f64()*1000.0,samples[512] as f64/1000.0,samples[972] as f64/1000.0,reader.cache_hits(),reader.pages());
        }
        _ => return Err("unknown command".into()),
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::{Seek, SeekFrom, Write},
        os::unix::fs::PermissionsExt,
    };
    #[test]
    fn exact_rows_and_bounds() {
        let d = tempfile::tempdir().unwrap();
        fs::set_permissions(d.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let p = d.path().join("rows");
        let input = (0..1000).map(|i| synthetic(i, 123)).collect::<Vec<_>>();
        rows::build(&p, input.len() as u64, input.clone()).unwrap();
        let mut r = rows::Reader::open(&p).unwrap();
        for row in &input {
            assert_eq!(r.get(&row.namespace, &row.key).unwrap(), Some(row.clone()))
        }
        assert_eq!(
            r.range("table000", "k0000000011", "k0000000021", 256)
                .unwrap(),
            input[11..21]
        );
        assert!(r.get("table001", "k0000000000").unwrap().is_none());
        assert!(r
            .range("table000", "k0000000021", "k0000000011", 10)
            .unwrap()
            .is_empty());
        assert!(r
            .range("table000", "k0000000000", "k0000000010", 257)
            .is_err());
        assert!(rows::build(&p, 0, []).is_err());
        let before = fs::read(&p).unwrap();
        let mut file = fs::OpenOptions::new().write(true).open(&p).unwrap();
        file.seek(SeekFrom::Start(64)).unwrap();
        file.write_all(b"X").unwrap();
        assert!(r.get("table000", "k0000000000").is_err());
        assert!(rows::Reader::open(&p).is_err());
        drop(file);
        for (i, bytes) in [
            before[..before.len() - 1].to_vec(),
            {
                let mut x = before.clone();
                x.push(0);
                x
            },
            {
                let mut x = before.clone();
                let last = x.len() - 1;
                x[last] ^= 1;
                x
            },
            {
                let mut x = before.clone();
                x[8] ^= 1;
                x
            },
        ]
        .into_iter()
        .enumerate()
        {
            let q = d.path().join(format!("bad{i}"));
            fs::write(&q, bytes).unwrap();
            fs::set_permissions(&q, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(rows::Reader::open(&q).is_err());
        }
    }
    #[test]
    fn native_log_row_parity() {
        use sedravasql_native_engine::{
            NativeChange, NativeLog, NativeMutation, TransactionalStore,
        };
        let d = tempfile::tempdir().unwrap();
        fs::set_permissions(d.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let source = d.path().join("source.log");
        let mut log = NativeLog::create(&source).unwrap();
        for n in ["catalog", "equipment"] {
            for batch in 0..4 {
                let changes = (0..16)
                    .map(|i| NativeMutation {
                        namespace: n.into(),
                        key: format!("k{:04}", batch * 16 + i),
                        expected_revision: 0,
                        change: NativeChange::Put(format!("Запись {i}")),
                    })
                    .collect::<Vec<_>>();
                log.commit_batch(&format!("b38-{n}-batch-{batch:03}"), &changes)
                    .unwrap();
            }
        }
        log.commit_batch(
            "b38-edit-and-delete",
            &[
                NativeMutation {
                    namespace: "catalog".into(),
                    key: "k0001".into(),
                    expected_revision: 1,
                    change: NativeChange::Put("Изменено".into()),
                },
                NativeMutation {
                    namespace: "equipment".into(),
                    key: "k0001".into(),
                    expected_revision: 1,
                    change: NativeChange::Delete,
                },
            ],
        )
        .unwrap();
        log.verify().unwrap();
        let mut entries = Vec::new();
        for ns in ["catalog", "equipment"] {
            entries.extend(log.scan_namespace(ns, None, 256).unwrap());
        }
        let before = fs::read(&source).unwrap();
        let target = d.path().join("rows");
        rows::build(&target, entries.len() as u64, entries.clone()).unwrap();
        let mut image = rows::Reader::open(&target).unwrap();
        for entry in &entries {
            assert_eq!(
                image.get(&entry.namespace, &entry.key).unwrap(),
                log.read(&entry.namespace, &entry.key).unwrap()
            );
        }
        assert_eq!(
            image.range("catalog", "k0000", "k0064", 256).unwrap(),
            entries[..64]
        );
        assert_eq!(
            image.range("equipment", "k0000", "k0064", 256).unwrap(),
            entries[64..]
        );
        assert_eq!(
            image.get("equipment", "k0001").unwrap().unwrap().value,
            None
        );
        assert_eq!(fs::read(&source).unwrap(), before);
        drop(log);
        let mut reopened = rows::Reader::open(&target).unwrap();
        assert_eq!(
            reopened.get("catalog", "k0001").unwrap().unwrap().revision,
            2
        );
        assert_eq!(
            reopened
                .get("equipment", "k0001")
                .unwrap()
                .unwrap()
                .revision,
            2
        );
    }
    #[test]
    fn recomputed_hash_does_not_bypass_structure() {
        use sha2::{Digest, Sha256};
        let d = tempfile::tempdir().unwrap();
        fs::set_permissions(d.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let p = d.path().join("rows");
        rows::build(&p, 3, (1..4).map(|i| synthetic(i, 16))).unwrap();
        let original = fs::read(&p).unwrap();
        let start = u64::from_be_bytes(original[16..24].try_into().unwrap()) as usize;
        let stride = 55 + 8 + 11;
        for i in 0..5 {
            let mut x = original.clone();
            let a = start + 16 + stride;
            match i {
                0 => {
                    let key = original[start + 18..start + 16 + 21].to_vec();
                    x[a + 2..a + 21].copy_from_slice(&key);
                }
                1 => {
                    x[a + 21 + 8..a + 21 + 16].copy_from_slice(&0u64.to_be_bytes());
                }
                2 => {
                    x[a + 21..a + 21 + 8].fill(0);
                }
                3 => {
                    x[a + 21 + 20] = 0;
                }
                _ => {
                    x[start + 4063] = 1;
                }
            }
            let h = Sha256::digest(&x[start..start + 4064]);
            x[start + 4064..start + 4096].copy_from_slice(&h);
            let q = d.path().join(format!("rehash{i}"));
            fs::write(&q, x).unwrap();
            fs::set_permissions(&q, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(rows::Reader::open(&q).is_err());
        }
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&p, &link).unwrap();
        assert!(rows::Reader::open(&link).is_err());
        let hard = d.path().join("hard");
        fs::hard_link(&p, &hard).unwrap();
        assert!(rows::Reader::open(&p).is_err());
        fs::remove_file(hard).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(rows::Reader::open(&p).is_err());
    }
    #[test]
    fn tree_coverage_and_cross_page_ranges() {
        use sha2::{Digest, Sha256};
        let d = tempfile::tempdir().unwrap();
        fs::set_permissions(d.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let p = d.path().join("rows");
        let input = (0..5000).map(|i| synthetic(i, 23)).collect::<Vec<_>>();
        rows::build(&p, input.len() as u64, input.clone()).unwrap();
        let mut r = rows::Reader::open(&p).unwrap();
        assert!(r.pages() > 32);
        for row in &input {
            assert_eq!(r.get(&row.namespace, &row.key).unwrap(), Some(row.clone()));
        }
        assert_eq!(
            r.range("table000", "k0000000049", "k0000000305", 256)
                .unwrap(),
            input[49..305]
        );
        assert!(r
            .range("table000", "k0000005001", "k0000005010", 10)
            .unwrap()
            .is_empty());
        assert!(r.get("aaa", "missing").unwrap().is_none());
        assert!(r.get("zzz", "missing").unwrap().is_none());
        assert!(r.cache_hits() > 0);
        let original = fs::read(&p).unwrap();
        let start = u64::from_be_bytes(original[16..24].try_into().unwrap()) as usize;
        let leaves = u32::from_be_bytes(original[40..44].try_into().unwrap()) as usize;
        for i in 0..4 {
            let mut x = original.clone();
            let page = start + leaves * 4096;
            match i {
                0 => {
                    x[page + 16 + 21..page + 16 + 25].copy_from_slice(&1u32.to_be_bytes());
                } // omitted first child
                1 => {
                    x[page + 16 + 20] = b'1';
                } // wrong separator
                2 => {
                    x[page + 16 + 25 + 21..page + 16 + 25 + 25]
                        .copy_from_slice(&0u32.to_be_bytes());
                } // repeated child
                _ => {
                    x[page + 16 + 21..page + 16 + 25]
                        .copy_from_slice(&(leaves as u32).to_be_bytes());
                } // self pointer
            }
            let h = Sha256::digest(&x[page..page + 4064]);
            x[page + 4064..page + 4096].copy_from_slice(&h);
            let q = d.path().join(format!("tree{i}"));
            fs::write(&q, x).unwrap();
            fs::set_permissions(&q, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(rows::Reader::open(&q).is_err());
        }
    }
    #[test]
    fn positional_and_cache_parity() {
        let d = tempfile::tempdir().unwrap();
        fs::set_permissions(d.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let p = d.path().join("rows");
        let input = (0..5000).map(|i| synthetic(i, 113)).collect::<Vec<_>>();
        rows::build(&p, input.len() as u64, input.clone()).unwrap();
        assert!(rows::Reader::open_config(&p, 0, true, false).is_err());
        assert!(rows::Reader::open_config(&p, 1025, true, false).is_err());
        for cache in [1, 32, 256, 1024] {
            let mut r = rows::Reader::open_config(&p, cache, true, true).unwrap();
            for i in 0..1024 {
                let e = &input[(i * 7919) % input.len()];
                assert_eq!(r.get(&e.namespace, &e.key).unwrap(), Some(e.clone()));
            }
            assert_eq!(
                r.range("table000", "k0000000049", "k0000000305", 256)
                    .unwrap(),
                input[49..305]
            );
            assert!(r.get("zzz", "missing").unwrap().is_none());
        }
        let mut r = rows::Reader::open_config(&p, 1024, true, false).unwrap();
        let e = &input[1];
        assert_eq!(r.get(&e.namespace, &e.key).unwrap(), Some(e.clone()));
        let mut f = fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.seek(SeekFrom::Start(4096)).unwrap();
        f.write_all(b"X").unwrap();
        assert!(r.get(&e.namespace, &e.key).is_err());
    }
    #[test]
    fn refuses_bad_build_and_preserves_empty() {
        let d = tempfile::tempdir().unwrap();
        fs::set_permissions(d.path(), fs::Permissions::from_mode(0o700)).unwrap();
        for (i, input) in [
            vec![synthetic(1, 3), synthetic(0, 3)],
            vec![synthetic(1, 3), synthetic(1, 3)],
            vec![synthetic(1, 3)],
        ]
        .into_iter()
        .enumerate()
        {
            let p = d.path().join(format!("bad{i}"));
            assert!(rows::build(&p, 2, input).is_err());
            assert!(rows::Reader::open(&p).is_err());
        }
        let p = d.path().join("empty");
        rows::build(&p, 0, []).unwrap();
        assert!(rows::Reader::open(&p)
            .unwrap()
            .get("a", "b")
            .unwrap()
            .is_none());
        let p = d.path().join("values");
        let a = NativeEntry {
            namespace: "a".repeat(128),
            key: "b".repeat(128),
            revision: u64::MAX,
            value: Some("".into()),
        };
        let b = NativeEntry {
            key: "c".repeat(128),
            value: Some("я".repeat(32768)),
            ..a.clone()
        };
        rows::build(&p, 2, [a.clone(), b.clone()]).unwrap();
        let mut r = rows::Reader::open(&p).unwrap();
        assert_eq!(r.get(&a.namespace, &a.key).unwrap(), Some(a));
        assert_eq!(r.get(&b.namespace, &b.key).unwrap(), Some(b));
    }
}
