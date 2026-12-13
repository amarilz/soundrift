use std::{env, path::Path};

use soundrift::audio::{Mp3, discover};

#[test]
#[ignore = "requires generated MP3 fixtures; see README"]
fn representative_mp3s() {
    let directory = env::var_os("SOUNDRIFT_TEST_MP3_DIR").expect("fixture directory");
    let (files, warnings) = discover(Path::new(&directory)).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(files.len() >= 3);
    for file in files {
        let duration = file.frames as f64 / f64::from(file.rate);
        let expected = if file.path.file_stem().unwrap() == "long" {
            7200.0
        } else {
            6.0
        };
        assert!(
            (duration - expected).abs() < 0.1,
            "{}: {duration}",
            file.path.display()
        );
        for frame in [file.frames / 2, 0, file.frames - 1, file.frames / 3] {
            let mut decoder = Mp3::from_frame(&file, frame).unwrap();
            let channels = usize::from(decoder.channels.get());
            for _ in 0..channels {
                assert!(decoder.next_sample().unwrap().is_some());
            }
            if frame == file.frames - 1 {
                assert!(decoder.next_sample().unwrap().is_none());
            }
        }
        let frame = u64::from(file.rate) * 3;
        let mut sequential = Mp3::from_frame(&file, 0).unwrap();
        let channels = usize::from(sequential.channels.get());
        for _ in 0..frame * channels as u64 {
            sequential.next_sample().unwrap().unwrap();
        }
        let mut sought = Mp3::from_frame(&file, frame).unwrap();
        for _ in 0..64 {
            let expected = sequential.next_sample().unwrap().unwrap();
            let actual = sought.next_sample().unwrap().unwrap();
            assert!((expected - actual).abs() < 1e-5, "{expected} vs {actual}");
        }
    }
}
