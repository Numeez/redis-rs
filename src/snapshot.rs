use std::{
    fs::{self, File, create_dir_all},
    io::{
        self,
        ErrorKind::{self},
        Read, Write,
    },
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::{
    hash::{HMap, Value},
    key::TTLEntry,
    min_heap::MinHeap,
    zset::ZSet,
};

const VERSION: u32 = 1;
const MAGIC: &[u8; 4] = b"RRDB";

pub fn save_snapshot(store: &HMap, path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        create_dir_all(dir)?;
    }
    let bytes = encode_snapshot(store);
    let tmp = path.with_extension("rrdb.tmp");
    let mut file = File::create(&tmp)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn encode_snapshot(store: &HMap) -> Vec<u8> {
    let mut buffer: Vec<u8> = Vec::with_capacity(1024);
    buffer.extend_from_slice(MAGIC);
    buffer.extend_from_slice(&VERSION.to_le_bytes());
    store.encode(&mut buffer);
    buffer.push(crate::hash::EOF);
    let checksum = crate::hash::hash(&buffer);
    buffer.extend_from_slice(&checksum.to_le_bytes());
    buffer
}

pub fn load_snapshot(path: &Path) -> io::Result<Option<(HMap, MinHeap<TTLEntry>)>> {
    let mut store = HMap::new(4);
    let mut ttl_entries = MinHeap::<TTLEntry>::new();
    let bytes = match std::fs::read(path) {
        Ok(val) => val,
        Err(e) => {
            if e.kind() == ErrorKind::NotFound {
                return Ok(None);
            } else {
                return Err(e);
            }
        }
    };
    if bytes.len() < 17 {
        return Err(io::Error::other("snapshot too short"));
    }
    let (body, stored) = bytes.split_at(bytes.len() - 8);

    if stored != crate::hash::hash(body).to_le_bytes() {
        return Err(io::Error::other("corrupted file"));
    }

    let mut cursor: &[u8] = body;
    let mut buffer = [0u8; 4];
    cursor.read_exact(&mut buffer)?;
    if &buffer != MAGIC {
        return Err(io::Error::other("invalid magic number"));
    }
    cursor.read_exact(&mut buffer)?;
    if buffer != VERSION.to_le_bytes() {
        return Err(io::Error::other("invalid version"));
    }
    let mut marker = [0u8; 1];
    loop {
        cursor.read_exact(&mut marker)?;
        match marker[0] {
            crate::hash::EOF => {
                break;
            }
            crate::hash::ENTRY => {
                let key_length = read_u32(&mut cursor)?;
                let key = read_bytes(&mut cursor, key_length as usize)?;
                let expire = read_i64(&mut cursor)?;
                let value = Value::decode(&mut cursor)?;

                let deadline = if expire == -1 {
                    None
                } else {
                    match from_unix_ms(expire) {
                        Some(d) => Some(d),
                        None => continue,
                    }
                };

                store.insert(key.clone(), value);

                if let Some(deadline) = deadline {
                    if let Some(node) = store.look_up_mut_node(&key) {
                        node.deadline = Some(deadline);
                    }
                    ttl_entries.insert(TTLEntry::new(key, deadline));
                }
            }

            _ => {
                return Err(io::Error::other("corrupt file"));
            }
        }
    }
    if !cursor.is_empty() {
        return Err(io::Error::other("unexpected bytes after EOF"));
    }
    Ok(Some((store, ttl_entries)))
}

impl Value {
    pub fn decode(buffer: &mut &[u8]) -> std::io::Result<Value> {
        let mut marker = [0u8; 1];
        buffer.read_exact(&mut marker)?;
        let value = match marker[0] {
            crate::hash::TYPE_STR => {
                let value_length = read_u32(buffer)?;
                let value = read_bytes(buffer, value_length as usize)?;
                Value::Str(value)
            }
            crate::hash::TYPE_ZSET => {
                let mut zset = ZSet::new();
                let count = read_u32(buffer)?;
                for _ in 0..count {
                    let name_length = read_u32(buffer)?;
                    let name = read_bytes(buffer, name_length as usize)?;
                    let score = read_f64(buffer)?;
                    let value = String::from_utf8(name)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    _ = zset.add(&value, score);
                }
                Value::ZSet(zset)
            }
            _ => {
                return Err(io::Error::other("invalid value type"));
            }
        };
        Ok(value)
    }
}

fn from_unix_ms(ms: i64) -> Option<Instant> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_millis() as i64;
    if ms <= now_ms {
        return None;
    }
    Some(Instant::now() + Duration::from_millis((ms - now_ms) as u64))
}

fn read_u32(body: &mut &[u8]) -> std::io::Result<u32> {
    let mut b = [0u8; 4];
    body.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}
fn read_bytes(body: &mut &[u8], n: usize) -> std::io::Result<Vec<u8>> {
    let mut v = vec![0u8; n];
    body.read_exact(&mut v)?;
    Ok(v)
}

fn read_i64(buffer: &mut &[u8]) -> std::io::Result<i64> {
    let mut b = [0u8; 8];
    buffer.read_exact(&mut b)?;
    Ok(i64::from_le_bytes(b))
}
fn read_f64(buffer: &mut &[u8]) -> std::io::Result<f64> {
    let mut b = [0u8; 8];
    buffer.read_exact(&mut b)?;
    Ok(f64::from_le_bytes(b))
}

#[test]
fn save_one_key() {
    let mut store = HMap::new(4);
    store.insert(b"name".to_vec(), Value::Str(b"numeez".to_vec()));
    save_snapshot(&store, Path::new("/tmp/test.rrdb")).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::{HMap, Value};
    use crate::key::TTLEntry;
    use crate::min_heap::MinHeap;
    use crate::zset::ZSet;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    fn temp_path(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "redis-rs-test-{}-{}.rrdb",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("rrdb.tmp"));
        path
    }

    fn save_and_load(name: &str, store: &HMap) -> (HMap, MinHeap<TTLEntry>) {
        let path = temp_path(name);
        save_snapshot(store, &path).expect("save failed");
        let loaded = load_snapshot(&path)
            .expect("load failed")
            .expect("snapshot file should exist");
        let _ = std::fs::remove_file(&path);
        loaded
    }

    fn get_str(store: &mut HMap, key: &[u8]) -> Option<Vec<u8>> {
        match store.look_up(key) {
            Some(Value::Str(v)) => Some(v.clone()),
            Some(Value::ZSet(_)) => panic!("expected a string for {:?}", key),
            None => None,
        }
    }

    fn write_with_checksum(path: &Path, body: &[u8]) {
        let mut bytes = body.to_vec();
        let checksum = crate::hash::hash(&bytes);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn missing_file_returns_none() {
        let path = temp_path("missing");
        let result = load_snapshot(&path).expect("missing file should not be an error");
        assert!(result.is_none());
    }

    #[test]
    fn empty_store_round_trip() {
        let store = HMap::new(4);
        let (loaded, mut ttl) = save_and_load("empty", &store);
        assert_eq!(loaded.len(), 0);
        assert!(ttl.delete().is_none());
    }

    #[test]
    fn strings_round_trip() {
        let cases: Vec<(&str, Vec<u8>, Vec<u8>)> = vec![
            ("simple", b"name".to_vec(), b"numeez".to_vec()),
            ("empty value", b"empty".to_vec(), Vec::new()),
            ("empty key", Vec::new(), b"value for empty key".to_vec()),
            (
                "binary bytes",
                b"bin".to_vec(),
                vec![0x00, 0xff, 0x0a, 0x00, 0xfe],
            ),
            ("utf-8", "नमस्ते".as_bytes().to_vec(), "é".as_bytes().to_vec()),
            ("key length 255", vec![b'k'; 255], b"v255".to_vec()),
            ("key length 511", vec![b'q'; 511], b"v511".to_vec()),
            ("large value", b"large".to_vec(), vec![b'x'; 1 << 20]),
        ];

        let mut store = HMap::new(4);
        for (_, key, value) in &cases {
            store.insert(key.clone(), Value::Str(value.clone()));
        }

        let (mut loaded, _) = save_and_load("strings", &store);
        assert_eq!(loaded.len(), cases.len());
        for (name, key, value) in &cases {
            assert_eq!(
                get_str(&mut loaded, key).as_ref(),
                Some(value),
                "case {name:?}: value mismatch"
            );
        }
    }

    #[test]
    fn sorted_set_round_trip() {
        let mut zset = ZSet::new();
        zset.add("alice", 10.0);
        zset.add("bob", -2.5);
        zset.add("", 0.0);
        zset.add("carol", f64::INFINITY);
        zset.add("दीपक", 1e300);

        let mut store = HMap::new(4);
        store.insert(b"board".to_vec(), Value::ZSet(zset));
        store.insert(b"empty-zset".to_vec(), Value::ZSet(ZSet::new()));

        let (mut loaded, _) = save_and_load("zset", &store);

        match loaded.look_up(b"board") {
            Some(Value::ZSet(z)) => {
                assert_eq!(z.len(), 5);
                assert_eq!(z.score("alice"), Some(10.0));
                assert_eq!(z.score("bob"), Some(-2.5));
                assert_eq!(z.score(""), Some(0.0));
                assert_eq!(z.score("carol"), Some(f64::INFINITY));
                assert_eq!(z.score("दीपक"), Some(1e300));
                let names: Vec<String> = z
                    .query(f64::NEG_INFINITY, "", 0, 10)
                    .iter()
                    .map(|k| k.name().to_string())
                    .collect();
                assert_eq!(names, vec!["bob", "", "alice", "दीपक", "carol"]);
            }
            other => panic!("expected a sorted set, got {other:?}"),
        }

        match loaded.look_up(b"empty-zset") {
            Some(Value::ZSet(z)) => assert_eq!(z.len(), 0),
            other => panic!("expected an empty sorted set, got {other:?}"),
        }
    }

    #[test]
    fn ttl_is_restored_on_node_and_heap() {
        let mut store = HMap::new(4);
        store.insert(b"session".to_vec(), Value::Str(b"token".to_vec()));
        store.insert(b"permanent".to_vec(), Value::Str(b"forever".to_vec()));
        let deadline = Instant::now() + Duration::from_secs(60);
        store.look_up_mut_node(b"session").unwrap().deadline = Some(deadline);

        let (mut loaded, mut ttl) = save_and_load("ttl", &store);

        let restored = loaded
            .look_up_node(b"session")
            .unwrap()
            .deadline
            .expect("session should still have a deadline");
        let remaining = restored.saturating_duration_since(Instant::now());
        assert!(
            remaining > Duration::from_secs(55) && remaining <= Duration::from_secs(61),
            "remaining ttl {remaining:?} should be about 60s"
        );

        assert!(
            loaded
                .look_up_node(b"permanent")
                .unwrap()
                .deadline
                .is_none()
        );

        let entry = ttl.delete().expect("heap should hold one entry");
        assert_eq!(entry.key, b"session".to_vec());
        assert_eq!(entry.deadline, restored);
        assert!(
            ttl.delete().is_none(),
            "keys without ttl must not be in the heap"
        );
    }

    #[test]
    fn expired_keys_are_skipped_and_following_keys_still_load() {
        let mut store = HMap::new(4);
        for i in 0..50 {
            store.insert(
                format!("key:{i}").into_bytes(),
                Value::Str(format!("v{i}").into_bytes()),
            );
        }
        let mut zset = ZSet::new();
        zset.add("m", 1.0);
        store.insert(b"expired-zset".to_vec(), Value::ZSet(zset));
        for key in [&b"key:0"[..], b"key:25", b"key:49", b"expired-zset"] {
            store.look_up_mut_node(key).unwrap().deadline = Some(Instant::now());
        }

        let path = temp_path("expired");
        save_snapshot(&store, &path).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let (mut loaded, mut ttl) = load_snapshot(&path).unwrap().unwrap();
        let _ = std::fs::remove_file(&path);

        for key in [&b"key:0"[..], b"key:25", b"key:49", b"expired-zset"] {
            assert!(
                loaded.look_up(key).is_none(),
                "{:?} should have been skipped",
                String::from_utf8_lossy(key)
            );
        }
        assert_eq!(loaded.len(), 47);
        for i in 1..49 {
            if i == 25 {
                continue;
            }
            let key = format!("key:{i}").into_bytes();
            assert_eq!(
                get_str(&mut loaded, &key),
                Some(format!("v{i}").into_bytes())
            );
        }
        assert!(ttl.delete().is_none());
    }

    #[test]
    fn many_keys_across_resizes_round_trip() {
        let mut store = HMap::new(4);
        let n = 20_000;
        for i in 0..n {
            store.insert(
                format!("key:{i}").into_bytes(),
                Value::Str(format!("value:{i}").into_bytes()),
            );
        }

        let (mut loaded, _) = save_and_load("many", &store);
        assert_eq!(loaded.len(), n);
        for i in 0..n {
            let key = format!("key:{i}").into_bytes();
            assert_eq!(
                get_str(&mut loaded, &key),
                Some(format!("value:{i}").into_bytes()),
                "key:{i}"
            );
        }
    }

    #[test]
    fn save_overwrites_previous_snapshot_and_leaves_no_temp_file() {
        let path = temp_path("overwrite");

        let mut first = HMap::new(4);
        first.insert(b"a".to_vec(), Value::Str(b"old".to_vec()));
        first.insert(b"gone".to_vec(), Value::Str(b"x".to_vec()));
        save_snapshot(&first, &path).unwrap();

        let mut second = HMap::new(4);
        second.insert(b"a".to_vec(), Value::Str(b"new".to_vec()));
        save_snapshot(&second, &path).unwrap();

        assert!(
            !path.with_extension("rrdb.tmp").exists(),
            "temp file should be renamed away"
        );

        let (mut loaded, _) = load_snapshot(&path).unwrap().unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(loaded.len(), 1);
        assert_eq!(get_str(&mut loaded, b"a"), Some(b"new".to_vec()));
        assert!(loaded.look_up(b"gone").is_none());
    }

    #[test]
    fn exact_bytes_for_one_key() {
        let mut store = HMap::new(4);
        store.insert(b"name".to_vec(), Value::Str(b"numeez".to_vec()));
        let bytes = encode_snapshot(&store);

        let mut want = Vec::new();
        want.extend_from_slice(b"RRDB");
        want.extend_from_slice(&[1, 0, 0, 0]);
        want.push(0x00);
        want.extend_from_slice(&[4, 0, 0, 0]);
        want.extend_from_slice(b"name");
        want.extend_from_slice(&[0xff; 8]);
        want.push(0x00);
        want.extend_from_slice(&[6, 0, 0, 0]);
        want.extend_from_slice(b"numeez");
        want.push(0xff);
        let checksum = crate::hash::hash(&want);
        want.extend_from_slice(&checksum.to_le_bytes());

        assert_eq!(bytes, want);
    }

    #[test]
    fn corrupt_files_are_rejected() {
        let mut store = HMap::new(4);
        store.insert(b"name".to_vec(), Value::Str(b"numeez".to_vec()));
        let good = encode_snapshot(&store);
        let body = &good[..good.len() - 8];

        let mut flipped = good.clone();
        flipped[14] ^= 0x01;

        let mut bad_magic = body.to_vec();
        bad_magic[0] = b'X';

        let mut bad_version = body.to_vec();
        bad_version[4] = 2;

        let mut bad_marker = body.to_vec();
        bad_marker[8] = 0x42;

        let mut bad_type = body.to_vec();
        bad_type[8 + 1 + 4 + 4 + 8] = 9;

        let mut missing_eof = body.to_vec();
        missing_eof.pop();

        let mut truncated_entry = b"RRDB".to_vec();
        truncated_entry.extend_from_slice(&[1, 0, 0, 0]);
        truncated_entry.push(0x00);
        truncated_entry.extend_from_slice(&[10, 0, 0, 0]);
        truncated_entry.extend_from_slice(b"abc");

        let mut bad_utf8_name = b"RRDB".to_vec();
        bad_utf8_name.extend_from_slice(&[1, 0, 0, 0]);
        bad_utf8_name.push(0x00);
        bad_utf8_name.extend_from_slice(&[1, 0, 0, 0]);
        bad_utf8_name.push(b'z');
        bad_utf8_name.extend_from_slice(&(-1i64).to_le_bytes());
        bad_utf8_name.push(0x01);
        bad_utf8_name.extend_from_slice(&[1, 0, 0, 0]);
        bad_utf8_name.extend_from_slice(&[2, 0, 0, 0]);
        bad_utf8_name.extend_from_slice(&[0xff, 0xfe]);
        bad_utf8_name.extend_from_slice(&1.0f64.to_le_bytes());
        bad_utf8_name.push(0xff);

        let raw_cases: Vec<(&str, Vec<u8>)> = vec![
            ("empty file", Vec::new()),
            ("too short", b"RRDB".to_vec()),
            ("flipped bit", flipped),
            ("truncated", good[..good.len() - 3].to_vec()),
        ];
        let checksummed_cases: Vec<(&str, Vec<u8>)> = vec![
            ("bad magic", bad_magic),
            ("bad version", bad_version),
            ("unknown marker", bad_marker),
            ("unknown value type", bad_type),
            ("missing eof", missing_eof),
            ("truncated entry", truncated_entry),
            ("invalid utf-8 member name", bad_utf8_name),
        ];

        for (name, bytes) in raw_cases {
            let path = temp_path(&format!("corrupt-raw-{}", name.replace(' ', "-")));
            std::fs::write(&path, &bytes).unwrap();
            let result = load_snapshot(&path);
            let _ = std::fs::remove_file(&path);
            assert!(result.is_err(), "case {name:?}: expected an error");
        }

        for (name, body) in checksummed_cases {
            let path = temp_path(&format!("corrupt-sum-{}", name.replace(' ', "-")));
            write_with_checksum(&path, &body);
            let result = load_snapshot(&path);
            let _ = std::fs::remove_file(&path);
            assert!(result.is_err(), "case {name:?}: expected an error");
        }
    }
}
