use std::io::Write;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use flate2::{Compression, write::ZlibEncoder};

use super::*;

// 1-bit indexed PNG: PLTE[0] is red; the decoder must expand the palette.
const RED: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABAQMAAAAl21bKAAAABlBMVEX/AAAAAP9sof2OAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==";

#[derive(Default)]
struct Screen {
    images: Images,
    id: u64,
}

impl Screen {
    fn at(&mut self, col: u16, row: i32, body: &str) -> (Option<String>, Advance) {
        self.images.command(
            format!("\x1b_G{body}\x1b\\").as_bytes(),
            col,
            row,
            Size::default(),
            &mut self.id,
        )
    }

    fn send(&mut self, body: &str) -> (Option<String>, Advance) {
        self.at(0, 0, body)
    }

    fn only(&self) -> &Placement {
        let mut all = self.images.placements();
        let placement = all.next().unwrap();
        assert!(all.next().is_none());
        placement
    }
}

fn zlib(data: &[u8]) -> Vec<u8> {
    let mut stream = ZlibEncoder::new(Vec::new(), Compression::fast());
    stream.write_all(data).unwrap();
    stream.finish().unwrap()
}

#[test]
fn chunked_png_appears_only_at_final_cursor_with_opaque_red_sample() {
    let mut s = Screen::default();
    assert_eq!(
        s.at(9, 3, &format!("a=T,f=100,i=24,m=1;{}", &RED[..32])),
        (None, None)
    );
    assert!(s.images.placements().next().is_none());
    assert_eq!(s.send(&format!("m=1;{}", &RED[32..])), (None, None));
    let (reply, advance) = s.at(7, 4, "m=0;");
    assert_eq!(reply.as_deref(), Some("\x1b_Gi=24;OK\x1b\\"));
    assert_eq!(advance, Some((1, 1)));
    let p = s.only();
    assert_eq!((p.col, p.row, p.destination), (7, 4, [0, 0, 1, 1]));
    let img = s.images.image(p.image).unwrap();
    assert_eq!(
        (img.width, img.height, img.rgba.as_slice()),
        (1, 1, &[255, 0, 0, 255][..])
    );
}

#[test]
fn invalid_or_cancelled_continuation_never_installs_partial_pixels() {
    for last in ["m=0;@@@=", "m=0;", "m=0;/wD/", "m=2;/w=="] {
        let mut s = Screen::default();
        s.send("a=T,i=3,s=1,v=1,m=1;AQID");
        let reply = s.send(last).0.unwrap();
        assert!(reply.starts_with("\x1b_Gi=3;EINVAL:"), "{reply:?}");
        assert!(s.images.placements().next().is_none());
        assert!(s.send("a=p,i=3").0.unwrap().contains("ENOENT:"));
    }
    let mut s = Screen::default();
    for cancel in ["a=d", "framer cancellation", "truncated APC"] {
        s.send("a=T,i=4,s=1,v=1,m=1;AQID");
        match cancel {
            "a=d" => {
                s.send(cancel);
            }
            "truncated APC" => {
                s.images
                    .command(b"\x1b_Gm=0;/w==\x1b", 0, 0, Size::default(), &mut s.id);
            }
            _ => s.images.cancel_pending(),
        }
        assert_eq!(s.send("m=0;/w=="), (None, None));
        assert!(s.send("a=p,i=4").0.unwrap().contains("ENOENT:"));
    }
}

#[test]
fn replacing_kitty_id_retires_all_old_placements_not_the_snapshot_pixels() {
    let mut s = Screen::default();
    s.send("a=T,i=11,p=6,s=1,v=1;AQIDBA==");
    let old = s.images.image(s.only().image).unwrap().clone();
    s.at(2, 1, "a=p,i=11");
    assert!(
        s.send("a=T,i=11,s=1,v=1;AAAA")
            .0
            .unwrap()
            .contains("EINVAL:")
    );
    assert_eq!(s.images.placements().count(), 2);
    assert_eq!(s.send("a=t,i=11,s=1,v=1,f=24;/wAA").1, None);
    assert!(s.images.placements().next().is_none());
    assert!(s.images.image(old.id).is_none());
    s.at(1, 1, "a=p,i=11,p=9");
    let (reply, advance) = s.at(3, 8, "a=p,i=11,p=9,C=1");
    assert_eq!(reply.as_deref(), Some("\x1b_Gi=11,p=9;OK\x1b\\"));
    assert_eq!(advance, None);
    let p = s.only();
    assert_eq!((p.col, p.row), (3, 8));
    assert_ne!(p.image, old.id);
    assert_eq!(s.images.image(p.image).unwrap().rgba, [255, 0, 0, 255]);
    assert_eq!(old.rgba, [1, 2, 3, 4]);
    let id = p.image;
    s.images = Images::default();
    s.send("a=T,i=11,s=1,v=1;AQIDBA==");
    assert_ne!(s.only().image, id);
}

#[test]
fn query_checks_raster_and_medium_without_mutation_and_obeys_quiet() {
    let mut s = Screen::default();
    s.send("a=T,i=7,s=1,v=1;AQIDBA==");
    let old = s.only().image;
    assert_eq!(
        s.send("i=7,s=1,v=1,a=q,t=d,f=24;AAAA").0.as_deref(),
        Some("\x1b_Gi=7;OK\x1b\\")
    );
    for medium in ['f', 't', 's'] {
        assert!(
            s.send(&format!("a=q,i=7,f=100,t={medium},q=1;L3RtcC9zZWNyZXQ="))
                .0
                .unwrap()
                .contains("ENOTSUP:")
        );
    }
    assert_eq!(s.send("a=q,i=7,s=1,v=1,q=1;AAAAAA=="), (None, None));
    assert_eq!(s.send("a=q,i=7,B=b,q=2"), (None, None));
    assert_eq!(s.send("a=q,s=1,v=1;AAAAAA=="), (None, None));
    assert_eq!(s.only().image, old);
    assert_eq!(s.images.image(old).unwrap().rgba, [1, 2, 3, 4]);
}

#[test]
fn zlib_requires_a_complete_exact_stream_and_rejects_truncated_png() {
    let mut s = Screen::default();
    let data = STANDARD.decode(RED).unwrap();
    let compressed = zlib(&data);
    let good = format!(
        "a=T,i=1,f=100,o=z,S={};{}",
        data.len(),
        STANDARD.encode(&compressed)
    );
    assert_eq!(s.send(&good).0.as_deref(), Some("\x1b_Gi=1;OK\x1b\\"));
    let old = s.only().image;
    let mut extra = compressed.clone();
    extra.push(0);
    for (bytes, size) in [
        (&compressed[..], 0),
        (&compressed[..], data.len() - 1),
        (&compressed[..compressed.len() - 1], data.len()),
        (&extra[..], data.len()),
    ] {
        let bad = format!("a=T,i=1,f=100,o=z,S={size};{}", STANDARD.encode(bytes));
        assert!(s.send(&bad).0.unwrap().contains("EINVAL:"));
    }
    let truncated = format!(
        "a=T,i=1,f=100;{}",
        STANDARD.encode(&data[..data.len() - 12])
    );
    assert!(s.send(&truncated).0.unwrap().contains("EINVAL:"));
    assert_eq!(s.only().image, old);
    s.send(&format!(
        "a=T,i=1,f=24,s=1,v=1,o=z;{}",
        STANDARD.encode(zlib(&[0, 255, 1]))
    ));
    assert_eq!(
        s.images.image(s.only().image).unwrap().rgba,
        [0, 255, 1, 255]
    );
}

#[test]
fn pathological_input_is_rejected_before_installation() {
    let mut s = Screen::default();
    for bad in [
        "i=1,s=4294967295,v=4294967295",
        "i=1,s=4000,v=4000",
        "i=1,f=100,S=4294967295,o=z",
        "i=1,a=T,s=1,v=1,c=4294967295;AAAAAA==",
    ] {
        assert!(s.send(bad).0.unwrap().contains("E2BIG:"));
    }
    let oversized = format!("i=1,f=100,m=1;{}", "A".repeat(4100));
    assert!(s.send(&oversized).0.unwrap().contains("E2BIG:"));
    assert!(s.send("a=p,i=1").0.unwrap().contains("ENOENT:"));
    for bad in [
        "i=1,a=T,s=1,v=1,U=1;AAAAAA==",
        "i=1,a=f",
        "i=1,t=f",
        "i=1,f=8,s=1,v=1",
    ] {
        assert!(s.send(bad).0.unwrap().contains("ENOTSUP:"));
    }
}

#[test]
fn crop_offset_letterbox_and_single_dimension_preserve_source_aspect() {
    let mut s = Screen::default();
    let data = STANDARD.encode([0u8; 8 * 4 * 3]);
    s.send(&format!(
        "a=T,i=1,p=2,s=8,v=4,f=24,x=2,y=1,w=4,h=200,X=1,Y=2;{data}"
    ));
    assert_eq!(s.only().source, [2, 1, 4, 3]);
    assert_eq!(s.only().destination, [1, 2, 4, 3]);
    let (_, advance) = s.send("a=p,i=1,p=2,c=3,r=3,X=4,Y=2,z=-3");
    assert_eq!(advance, Some((3, 3)));
    let p = s.only();
    assert_eq!(p.destination, [4, 20, 20, 10]);
    assert_eq!(p.z, -3);
    assert_eq!(s.send("a=p,i=1,p=2,r=2").1, Some((8, 2)));
    assert_eq!(s.only().destination, [0, 0, 64, 32]);
    assert_eq!(s.send("a=p,i=1,p=2,c=3,X=4").1, Some((3, 1)));
    assert_eq!(s.only().destination, [4, 0, 20, 10]);
    assert!(s.send("a=p,i=1,p=2,x=8").0.unwrap().contains("EINVAL:"));
    assert_eq!(s.only().source, [0, 0, 8, 4]);
}

#[test]
fn targeted_deletes_preserve_other_placements_and_reap_last_anonymous_reference() {
    let mut s = Screen::default();
    s.at(0, -5, "a=T,i=4,s=1,v=1;AAAAAA==");
    s.at(2, 3, "a=p,i=4,c=2,r=2,z=-2,p=1");
    assert_eq!(s.send("a=d,d=Q,x=4,y=5,z=-2"), (None, None));
    assert_eq!(s.only().row, -5);
    s.at(2, 2, "a=p,i=4,p=2");
    s.send("a=d,d=A");
    assert_eq!(s.only().row, -5);
    s.send("a=d,d=i,i=4");
    assert!(s.images.placements().next().is_none());
    assert!(s.send("a=p,i=4").0.unwrap().contains(";OK"));
    s.send("a=d,d=I,i=4");
    assert!(s.send("a=p,i=4").0.unwrap().contains("ENOENT:"));
    assert_eq!(s.send("a=T,s=1,v=1,p=9;AAAAAA==").0, None);
    let id = s.only().image;
    s.images.adjust(|_| false);
    assert!(s.images.image(id).is_none());
}

#[test]
fn latest_image_number_can_be_placed_and_deleted_without_colliding_with_older_ids() {
    let mut s = Screen::default();
    let reply = s.send("a=T,I=5,s=1,v=1;AQIDBA==").0.unwrap();
    let first = s.only().image;
    let client = reply
        .trim_start_matches("\x1b_Gi=")
        .split(',')
        .next()
        .unwrap();
    assert!(client.parse::<u32>().unwrap() != 0);
    assert!(reply.ends_with(",I=5;OK\x1b\\"));
    s.send("I=5,s=1,v=1;/wD//w==");
    s.send("a=p,I=5,p=2");
    let newest = s.images.placements().last().unwrap().image;
    assert_ne!(first, newest);
    s.send("a=d,d=N,I=5");
    assert!(s.images.image(newest).is_none());
    assert_eq!(s.only().image, first);
    assert_eq!(
        s.send("a=p,I=5").0,
        Some(format!("\x1b_Gi={client},I=5;OK\x1b\\"))
    );
}
