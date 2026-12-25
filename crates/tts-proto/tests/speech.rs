//! Cutting an answer into requests, and decoding the audio that comes back.
use tts_proto::{mulaw, pieces};

fn cut(text: &str, max: usize) -> Vec<&str> {
    pieces(text, max).collect()
}

#[test]
fn pieces_end_where_a_speaker_would_pause() {
    assert_eq!(cut("One. Two is 2.5 long. Three?", 100), ["One. Two is 2.5 long. Three?"]);
    assert_eq!(cut("One. Two is 2.5 long. Three?", 24), ["One. Two is 2.5 long.", "Three?"]);
    assert_eq!(cut("First, a comma and more", 16), ["First,", "a comma and more"]);
    assert_eq!(cut("no sentence end here", 12), ["no sentence", "end here"]);
    assert_eq!(cut("unbreakable", 4), ["unbr", "eaka", "ble"]);
    assert_eq!(cut("ééé", 1), ["é", "é", "é"]);
    assert_eq!(cut("  ", 5), Vec::<&str>::new());
}

#[test]
fn mulaw_reference_values() {
    // ITU-T G.711: the extremes, both zeros, and the smallest steps.
    let known = [(0x00, -32124), (0x80, 32124), (0xFF, 0), (0x7F, 0), (0xFE, 8), (0x7E, -8), (0xEF, 132)];
    for (byte, sample) in known {
        assert_eq!(mulaw(byte), sample, "{byte:#x}");
    }
    // Louder codes give louder samples, all the way.
    assert!((0x80..0xFFu8).all(|b| mulaw(b) > mulaw(b + 1)));
}
