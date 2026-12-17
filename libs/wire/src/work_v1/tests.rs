use super::*;
use futures::{executor::block_on, io::AsyncWriteExt};
use std::io::{Cursor, Read, Write};
use std::sync::{Arc, Mutex};

// Short writes and a Pending between writes force the adapter to retain the
// exact remaining ciphertext, including across the final close.
#[derive(Default)]
struct Fragmented {
    input: Cursor<Vec<u8>>,
    output: Arc<Mutex<Vec<u8>>>,
    pending: bool,
    pause_reads: bool,
}

impl AsyncRead for Fragmented {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        if self.pause_reads {
            self.pending = !self.pending;
            if self.pending {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
        }
        let n = buf.len().min(3);
        Poll::Ready(Read::read(&mut self.input, &mut buf[..n]))
    }
}

impl AsyncWrite for Fragmented {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.pending = !self.pending;
        if self.pending {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let n = buf.len().min(19);
        self.output.lock().unwrap().extend_from_slice(&buf[..n]);
        Poll::Ready(Ok(n))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

fn decode(wire: Vec<u8>, compressed: bool, key: Option<[u8; 16]>) -> io::Result<Vec<u8>> {
    let source = Fragmented {
        input: Cursor::new(wire),
        ..Default::default()
    };
    let mut value = Vec::new();
    block_on(wrap(source, compressed, key).read_to_end(&mut value))?;
    Ok(value)
}

#[test]
fn multi_block_short_io_and_close() {
    let data: Vec<u8> = (0..2 * BLOCK + 31).map(|i| (i % 251) as u8).collect();
    for compression in [false, true] {
        for key in [None, Some([7; 16])] {
            let sink = Fragmented::default();
            let output = sink.output.clone();
            let mut stream = wrap(sink, compression, key);
            block_on(async {
                stream.write_all(&data).await.unwrap();
                stream.close().await.unwrap();
            });
            let wire = output.lock().unwrap().clone();
            if compression && key.is_none() {
                let mut reference = Vec::new();
                snap::read::FrameDecoder::new(wire.as_slice())
                    .read_to_end(&mut reference)
                    .unwrap();
                assert_eq!(reference, data);
                assert!(wire.len() < data.len());
            }
            assert_eq!(decode(wire, compression, key).unwrap(), data);
        }
    }
}

#[test]
fn write_reuses_initialized_storage_without_exposing_old_bytes() {
    use rand::{rngs::StdRng, RngCore, SeedableRng};
    let mut noise = vec![0; BLOCK];
    StdRng::seed_from_u64(72).fill_bytes(&mut noise);
    let plain = vec![b'q'; BLOCK];
    let segments: [&[u8]; 6] = [&noise, b"x", &plain, &noise[..311], &plain[..16383], b"end"];
    for (compressed, key) in [(true, None), (true, Some([17; 16])), (false, Some([19; 16]))] {
        let sink = Fragmented::default();
        let output = sink.output.clone();
        let mut stream = wrap(sink, compressed, key);
        block_on(async {
            for data in segments {
                stream.write_all(data).await.unwrap();
                stream.flush().await.unwrap();
            }
            stream.close().await.unwrap();
        });
        let wire = output.lock().unwrap().clone();
        if key.is_none() {
            let mut reference = snap::write::FrameEncoder::new(Vec::new());
            for data in segments {
                reference.write_all(data).unwrap();
                reference.flush().unwrap();
            }
            let expected = reference.into_inner().unwrap();
            assert_eq!(wire.len(), expected.len());
            assert!(wire == expected);
        }
        assert!(decode(wire, compressed, key).unwrap() == segments.concat());
    }
}

#[test]
fn reads_standard_snappy_frames_and_skippable_chunks() {
    let mut framed = snap::write::FrameEncoder::new(Vec::new());
    framed.write_all(b"standard frame").unwrap();
    let encoded = framed.into_inner().unwrap();
    let mut wire = IDENTIFIER.to_vec();
    wire.extend_from_slice(&[0xfe, 2, 0, 0, 1, 2]);
    wire.extend_from_slice(&encoded);
    assert_eq!(decode(wire, true, None).unwrap(), b"standard frame");
}

fn append_chunk(wire: &mut Vec<u8>, kind: u8, plain: &[u8]) {
    let compressed;
    let bytes = if kind == 0 {
        compressed = Encoder::new().compress_vec(plain).unwrap();
        &compressed[..]
    } else {
        plain
    };
    wire.push(kind);
    wire.extend_from_slice(&((bytes.len() + 4) as u32).to_le_bytes()[..3]);
    wire.extend_from_slice(&checksum(plain).to_le_bytes());
    wire.extend_from_slice(bytes);
}

#[test]
fn partial_reads_retain_exact_ranges_across_frame_types_and_pending() {
    let mut wire = IDENTIFIER.to_vec();
    let mut expected = Vec::new();
    for (kind, size) in [(0, BLOCK), (1, BLOCK), (0, 5), (1, 0), (1, 2), (0, 19)] {
        let bytes = vec![size as u8 ^ kind; size];
        append_chunk(&mut wire, kind, &bytes);
        expected.extend_from_slice(&bytes);
    }
    let mut stream = wrap(
        Fragmented {
            input: Cursor::new(wire),
            pause_reads: true,
            ..Default::default()
        },
        true,
        None,
    );
    let mut buf = [0; 127];
    let mut output = Vec::new();
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    // Drop each pending read and resume with a fresh request on the same stream.
    loop {
        match Pin::new(&mut stream).poll_read(&mut cx, &mut buf) {
            Poll::Pending => continue,
            Poll::Ready(Ok(0)) => break,
            Poll::Ready(Ok(n)) => output.extend_from_slice(&buf[..n]),
            Poll::Ready(Err(err)) => panic!("{err}"),
        }
    }
    assert_eq!(output, expected);
}

#[test]
fn corrupted_chunk_never_exposes_new_or_previously_decoded_bytes() {
    for kind in [0, 1] {
        let mut wire = IDENTIFIER.to_vec();
        append_chunk(&mut wire, kind, &[7; 8192]);
        let bad = wire.len();
        append_chunk(&mut wire, kind, b"rejected");
        wire[bad + 4] ^= 1;
        append_chunk(&mut wire, kind, b"unreachable");
        let mut stream = wrap(futures::io::Cursor::new(wire), true, None);
        block_on(async {
            let mut output = Vec::new();
            let err = stream.read_to_end(&mut output).await.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(output, vec![7; 8192]);
            assert_eq!(stream.read(&mut [0; 16]).await.unwrap(), 0);
        });
    }
}

#[test]
fn direct_decode_interleaves_small_reads_and_clears_bad_blocks() {
    let full = vec![3; BLOCK];
    let mut wire = IDENTIFIER.to_vec();
    append_chunk(&mut wire, 0, &full);
    append_chunk(&mut wire, 0, &[4; 128]);
    append_chunk(&mut wire, 1, b"raw");
    let bad = wire.len();
    append_chunk(&mut wire, 0, &full);
    wire[bad + 4] ^= 1;
    let mut reader = SnappyInput {
        read: futures::io::Cursor::new(wire), identified: false,
        header: [0;4], filled: 0, encoded: vec![], decoded: vec![], ready: 0..0, ended: false,
    };
    block_on(async {
        let mut buf = vec![0; BLOCK];
        assert_eq!(reader.read(&mut buf).await.unwrap(), BLOCK);
        assert_eq!(buf, full);
        assert_eq!(reader.decoded.capacity(), 0);
        reader.read_exact(&mut buf[..17]).await.unwrap();
        assert_eq!(reader.read(&mut buf[17..]).await.unwrap(), 111);
        assert_eq!(&buf[..128], &[4; 128]);
        assert_eq!(reader.read(&mut buf).await.unwrap(), 3);
        assert_eq!(&buf[..3], b"raw");
        assert_eq!(reader.read(&mut buf).await.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(buf.iter().all(|&v| v == 0));
        assert_eq!(reader.read(&mut buf).await.unwrap(), 0);
    });
}

#[test]
fn metadata_run_yields_and_resumes_before_the_next_data_block() {
    let mut wire = IDENTIFIER.to_vec();
    for _ in 0..96 {
        wire.extend_from_slice(&[0xfe, 0, 0, 0]);
    }
    append_chunk(&mut wire, 1, b"ok");
    let mut stream = wrap(futures::io::Cursor::new(wire), true, None);
    let mut cx = Context::from_waker(futures::task::noop_waker_ref());
    let mut buf = [0; 2];
    assert!(Pin::new(&mut stream).poll_read(&mut cx, &mut buf).is_pending());
    block_on(stream.read_exact(&mut buf)).unwrap();
    assert_eq!(&buf, b"ok");
}

#[test]
fn broken_frames_fail_before_delivering_payload() {
    for chunk in [
        &[1, 1][..],                              // truncated header
        &[1, 8, 0, 0, 0, 0, 0, 0, 1],             // truncated payload
        &[0, 7, 0, 0, 0, 0, 0, 0, 0x81, 0x80, 4], // decoded size 65537
        &[1, 5, 0, 0, 0, 0, 0, 0, b'a'],          // checksum mismatch
        &[1, 0xff, 0xff, 0xff],                   // excessive allocation
        &[0x02, 0, 0, 0],                         // reserved mandatory type
        &[0xff, 1, 0, 0, 0],                      // bad repeated identifier
    ] {
        let mut wire = IDENTIFIER.to_vec();
        wire.extend_from_slice(chunk);
        assert!(decode(wire, true, None).is_err());
    }
    assert!(decode(vec![0xfe, 0, 0, 0], true, None).is_err());
    assert!(decode(vec![0; 15], false, Some([0; 16])).is_err());
    assert!(decode(Vec::new(), true, Some([0; 16])).unwrap().is_empty());
}

#[test]
fn fragmented_aes_cfb_vector() {
    // NIST SP 800-38A F.3.13 CFB128-AES128, first block.
    let key = [
        0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf, 0x4f,
        0x3c,
    ];
    let mut wire: Vec<u8> = (0..16).collect();
    wire.extend_from_slice(&[
        0x3b, 0x3f, 0xd9, 0x2e, 0xb7, 0x2d, 0xad, 0x20, 0x33, 0x34, 0x49, 0xf8, 0xe8, 0x3c, 0xfb,
        0x4a,
    ]);
    assert_eq!(
        decode(wire, false, Some(key)).unwrap(),
        [
            0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93,
            0x17, 0x2a
        ]
    );
}
