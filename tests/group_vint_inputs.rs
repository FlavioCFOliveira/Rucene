//! Group varints over every input type (rmp #741, row 265): all 256 flags, at
//! every distance from the end of the input at which the branch-less path of
//! `GroupVIntUtil.readGroupVInt` of Lucene 10.6.1 starts or stops applying,
//! and across every boundary of blocks, buffers and mapped segments.

use rucene::store::mmap::MMapDirectory;
use rucene::store::{
    ByteBuffersDataOutput, ByteBuffersIndexInput, DataOutput, Directory, IndexInput,
    NIOFSDirectory, NativeFSLockFactory, DEFAULT_IO_CONTEXT,
};
use rucene::util::GroupVIntUtil;

/// The group of `flag`: its bytes and the values they encode.
fn group(flag: usize) -> (Vec<u8>, [i32; 4]) {
    let mut bytes = vec![flag as u8];
    let mut values = [0i32; 4];
    for (i, value) in values.iter_mut().enumerate() {
        let length = ((flag >> (6 - 2 * i)) & 3) + 1;
        let mut word = [0u8; 4];
        for (b, byte) in word[..length].iter_mut().enumerate() {
            // High bits set, so that a wrong mask or a sign shows.
            *byte = 0x80 | (flag * 7 + i * 31 + b * 13) as u8;
        }
        bytes.extend_from_slice(&word[..length]);
        *value = i32::from_le_bytes(word);
    }
    (bytes, values)
}

/// The inputs a case is read through, each with its kind.
type Inputs = Vec<(String, Box<dyn IndexInput>)>;

/// Every flag's group after `lead` bytes and before `tail` bytes, in one
/// stream per case, each opened by `open`.
fn check(name: &str, open: &mut dyn FnMut(&[u8]) -> Inputs) {
    // The bytes left after the group decide the path: with none, a group of
    // four-byte values has 16 bytes after its flag and takes the fast one.
    for tail in [0usize, 1, 3, 12, 15, 16, 17, 40] {
        for lead in [0usize, 1, 5, 11, 15, 16, 30] {
            let mut stream = Vec::new();
            let mut cases = Vec::new();
            for flag in 0..256 {
                let (bytes, values) = group(flag);
                let start = stream.len() + lead;
                stream.extend(std::iter::repeat_n(0xEE, lead));
                stream.extend_from_slice(&bytes);
                cases.push((flag, start, stream.len(), values));
                stream.extend(std::iter::repeat_n(0xDD, tail));
            }
            for (kind, mut input) in open(&stream) {
                for (flag, start, end, values) in &cases {
                    // Inside the stream, then with only `tail` bytes left.
                    let mut dst = [-1i32; 6];
                    input.seek(*start as i64).unwrap();
                    GroupVIntUtil::read_group_vint_input(input.as_mut(), &mut dst, 1).unwrap();
                    let context = format!("{name}/{kind} flag {flag} lead {lead} tail {tail}");
                    assert_eq!(dst[1..5], values[..], "{context}");
                    assert_eq!((dst[0], dst[5]), (-1, -1), "{context}");
                    assert_eq!(input.file_pointer().unwrap(), *end as i64, "{context}");
                    if lead != 11 {
                        continue;
                    }
                    let mut slice = input
                        .slice(
                            "group",
                            (*start - 3) as i64,
                            (3 + end - start + tail) as i64,
                        )
                        .unwrap();
                    slice.seek(3).unwrap();
                    let mut dst = [-1i32; 4];
                    GroupVIntUtil::read_group_vint_input(slice.as_mut(), &mut dst, 0).unwrap();
                    assert_eq!(dst, *values, "slice of {context}");
                    assert_eq!(
                        slice.file_pointer().unwrap(),
                        (3 + end - start) as i64,
                        "slice of {context}"
                    );
                }
            }
        }
    }
}

/// `ByteBuffersIndexInput` over blocks of 16 bytes and of one block.
#[test]
fn over_byte_buffers() {
    check("byte buffers", &mut |bytes| {
        [4usize, 10, 20]
            .iter()
            .map(|&bits| {
                let mut out = ByteBuffersDataOutput::with_config(bits, bits, false).unwrap();
                out.write_bytes(bytes, 0, bytes.len()).unwrap();
                let input: Box<dyn IndexInput> = Box::new(ByteBuffersIndexInput::new(
                    out.to_data_input().unwrap(),
                    "groups",
                ));
                (format!("{bits} bits"), input)
            })
            .collect()
    });
}

/// A file of `bytes` opened by `dir`, whole and as the slice the buffered
/// inputs serve through their own buffer.
fn opened(dir: &dyn Directory, bytes: &[u8]) -> Inputs {
    let _ = dir.delete_file("groups");
    let mut out = dir.create_output("groups", &*DEFAULT_IO_CONTEXT).unwrap();
    out.write_bytes(bytes, 0, bytes.len()).unwrap();
    out.close().unwrap();
    let whole = dir.open_input("groups", &*DEFAULT_IO_CONTEXT).unwrap();
    let slice = whole.slice("whole", 0, whole.length()).unwrap();
    let clone = whole.clone_input().unwrap();
    vec![
        ("whole".to_string(), whole),
        ("slice".to_string(), slice),
        ("clone".to_string(), clone),
    ]
}

/// `MemorySegmentIndexInput` over one mapped segment and over segments of 16
/// bytes and more, so that groups cross them.
#[test]
fn over_memory_segments() {
    let temp = tempfile::tempdir().unwrap();
    for chunk in [16usize, 64, 1 << 30] {
        let dir =
            MMapDirectory::with_options(temp.path(), Box::new(NativeFSLockFactory), chunk).unwrap();
        check(&format!("mmap by {chunk}"), &mut |bytes| {
            opened(&dir, bytes)
        });
    }
}

/// `NIOFSIndexInput`, whose buffer of 1024 bytes the groups cross.
#[test]
fn over_nio_fs() {
    let temp = tempfile::tempdir().unwrap();
    let dir = NIOFSDirectory::open(temp.path()).unwrap();
    check("niofs", &mut |bytes| opened(&dir, bytes));
}
