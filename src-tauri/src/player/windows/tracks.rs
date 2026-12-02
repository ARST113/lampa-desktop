use super::protocol::TrackRequest;
use serde_json::{json, Value};
use windows::core::GUID;
use windows::Win32::Media::MediaFoundation::{
    IMFMediaEngineEx, MFAudioFormat_AAC, MFAudioFormat_Dolby_AC3, MFAudioFormat_Dolby_AC3_SPDIF,
    MFAudioFormat_Dolby_DDPlus, MFAudioFormat_MP3, MFAudioFormat_PCM, MFMediaType_Audio,
    MFMediaType_Subtitle, MFMediaType_Video, MFSubtitleFormat_SRT, MFSubtitleFormat_SSA,
    MFSubtitleFormat_TTML, MFSubtitleFormat_WebVTT, MFVideoFormat_H264, MFVideoFormat_H264_ES,
    MFVideoFormat_HEVC, MFVideoFormat_HEVC_ES, MFVideoFormat_MP4V, MFVideoFormat_WMV3,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SD_LANGUAGE,
    MF_SD_STREAM_NAME,
};
use windows::Win32::System::Com::StructuredStorage::{
    PropVariantClear, PropVariantToBSTR, PropVariantToGUID, PropVariantToUInt32,
    PropVariantToUInt64, PROPVARIANT,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrackKind {
    Audio,
    Video,
    Subtitle,
}

impl TrackKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Audio => "audio",
            Self::Video => "video",
            Self::Subtitle => "subtitle",
        }
    }
}

#[derive(Clone, Debug)]
pub struct TrackInfo {
    pub index: u32,
    pub kind: TrackKind,
    pub language: Option<String>,
    pub label: String,
    pub codec: Option<String>,
    pub selected: bool,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<f64>,
    pub channels: Option<u32>,
    pub sample_rate: Option<u32>,
    pub bits_per_sample: Option<u32>,
}

impl TrackInfo {
    pub fn id(&self) -> String {
        format!("{}:{}", self.kind.as_str(), self.index)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id(),
            "index": self.index,
            "kind": self.kind.as_str(),
            "type": self.kind.as_str(),
            "selected": self.selected,
            "language": self.language,
            "lang": self.language,
            "label": self.label,
            "title": self.label,
            "codec": self.codec,
            "width": self.width,
            "height": self.height,
            "frameRate": self.frame_rate,
            "channels": self.channels,
            "sampleRate": self.sample_rate,
            "bitsPerSample": self.bits_per_sample,
            "external": false,
        })
    }
}

/// Map an embedded mpv `track-list` entry to the existing frontend contract.
/// mpv's `id` (not `src-id` or FFmpeg stream index) is the value accepted by
/// `aid`/`sid`, so it is also the public track index used by TrackInfo.
pub fn from_mpv(value: &Value) -> Option<TrackInfo> {
    let kind = match value.get("type").and_then(Value::as_str)? {
        "audio" => TrackKind::Audio,
        "video" => TrackKind::Video,
        "sub" => TrackKind::Subtitle,
        _ => return None,
    };
    let index = value.get("id").and_then(Value::as_u64)?;
    if index > u64::from(u32::MAX) {
        return None;
    }
    let index = index as u32;
    let language = value
        .get("lang")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|language| !language.is_empty())
        .map(ToOwned::to_owned);
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(ToOwned::to_owned);
    let label = title.clone().unwrap_or_else(|| match language.as_deref() {
        Some(language) => format!("{} ({language})", kind.as_str()),
        None => format!("{} {}", kind.as_str(), index + 1),
    });
    let (width, height, frame_rate) = if kind == TrackKind::Video {
        (
            positive_u32(value, &["demux-w", "w"]),
            positive_u32(value, &["demux-h", "h"]),
            value
                .get("demux-fps")
                .and_then(Value::as_f64)
                .filter(|rate| rate.is_finite() && *rate > 0.0),
        )
    } else {
        (None, None, None)
    };
    Some(TrackInfo {
        index,
        kind,
        language,
        label,
        codec: value
            .get("codec")
            .and_then(Value::as_str)
            .filter(|codec| !codec.is_empty())
            .map(ToOwned::to_owned),
        selected: value
            .get("selected")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        width,
        height,
        frame_rate,
        channels: (kind == TrackKind::Audio)
            .then(|| positive_u32(value, &["demux-channel-count", "audio-channels"]))
            .flatten(),
        sample_rate: (kind == TrackKind::Audio)
            .then(|| positive_u32(value, &["demux-samplerate", "samplerate"]))
            .flatten(),
        bits_per_sample: None,
    })
}

fn positive_u32(value: &Value, names: &[&str]) -> Option<u32> {
    names.iter().find_map(|name| {
        value
            .get(*name)
            .and_then(Value::as_u64)
            .filter(|number| *number > 0 && *number <= u64::from(u32::MAX))
            .map(|number| number as u32)
    })
}

pub fn enumerate(engine: &IMFMediaEngineEx) -> Result<Vec<TrackInfo>, String> {
    let count = unsafe { engine.GetNumberOfStreams() }
        .map_err(|error| format!("cannot enumerate Media Engine streams: {error}"))?;
    if count > 256 {
        return Err("media source reports an unreasonable number of streams".into());
    }
    let mut tracks = Vec::with_capacity(count as usize);
    for index in 0..count {
        let Some(major) = guid_attribute(engine, index, &MF_MT_MAJOR_TYPE) else {
            continue;
        };
        let kind = if major == MFMediaType_Audio {
            TrackKind::Audio
        } else if major == MFMediaType_Video {
            TrackKind::Video
        } else if major == MFMediaType_Subtitle {
            TrackKind::Subtitle
        } else {
            continue;
        };
        let language = string_attribute(engine, index, &MF_SD_LANGUAGE);
        let stream_name = string_attribute(engine, index, &MF_SD_STREAM_NAME);
        let label = stream_name
            .clone()
            .unwrap_or_else(|| match language.as_deref() {
                Some(language) if !language.trim().is_empty() => {
                    format!("{} ({language})", kind.as_str())
                }
                _ => format!("{} {}", kind.as_str(), index + 1),
            });
        let subtype = guid_attribute(engine, index, &MF_MT_SUBTYPE);
        let selected = unsafe { engine.GetStreamSelection(index) }
            .unwrap_or_default()
            .as_bool();
        let (width, height, frame_rate) = if kind == TrackKind::Video {
            let size = u64_attribute(engine, index, &MF_MT_FRAME_SIZE);
            let rate = u64_attribute(engine, index, &MF_MT_FRAME_RATE);
            (
                size.map(|value| (value >> 32) as u32),
                size.map(|value| value as u32),
                rate.and_then(|value| {
                    let denominator = value as u32;
                    (denominator != 0).then_some(((value >> 32) as f64) / f64::from(denominator))
                }),
            )
        } else {
            (None, None, None)
        };
        tracks.push(TrackInfo {
            index,
            kind,
            language,
            label,
            codec: subtype.as_ref().map(|guid| codec_name(kind, *guid)),
            selected,
            width,
            height,
            frame_rate,
            channels: (kind == TrackKind::Audio)
                .then(|| u32_attribute(engine, index, &MF_MT_AUDIO_NUM_CHANNELS))
                .flatten(),
            sample_rate: (kind == TrackKind::Audio)
                .then(|| u32_attribute(engine, index, &MF_MT_AUDIO_SAMPLES_PER_SECOND))
                .flatten(),
            bits_per_sample: (kind == TrackKind::Audio)
                .then(|| u32_attribute(engine, index, &MF_MT_AUDIO_BITS_PER_SAMPLE))
                .flatten(),
        });
    }
    Ok(tracks)
}

pub fn select_embedded_of_kind(
    engine: &IMFMediaEngineEx,
    tracks: &[TrackInfo],
    request: &TrackRequest,
    expected_kind: TrackKind,
) -> Result<Option<u32>, String> {
    let selected = validate_embedded_selection(tracks, request, expected_kind)?;
    for track in tracks.iter().filter(|track| track.kind == selected.kind) {
        let enabled = track.index == selected.index;
        unsafe { engine.SetStreamSelection(track.index, enabled) }.map_err(|error| {
            format!(
                "cannot select {} stream {}: {error}",
                selected.kind.as_str(),
                track.index
            )
        })?;
    }
    unsafe { engine.ApplyStreamSelections() }
        .map_err(|error| format!("cannot apply stream selection: {error}"))?;
    Ok(Some(selected.index))
}

pub fn validate_embedded_selection<'a>(
    tracks: &'a [TrackInfo],
    request: &TrackRequest,
    expected_kind: TrackKind,
) -> Result<&'a TrackInfo, String> {
    let TrackRequest::Embedded(index) = request else {
        return Err(format!(
            "{} selection expects an embedded stream index",
            expected_kind.as_str()
        ));
    };
    // libmpv assigns IDs independently within video/audio/subtitle kinds.
    // Video 1, audio 1 and subtitle 1 may therefore coexist.
    if let Some(selected) = tracks
        .iter()
        .find(|track| track.index == *index && track.kind == expected_kind)
    {
        return Ok(selected);
    }
    if let Some(other) = tracks.iter().find(|track| track.index == *index) {
        return Err(format!(
            "stream {index} is {}, not {}",
            other.kind.as_str(),
            expected_kind.as_str()
        ));
    }
    Err(format!("stream {index} is not available"))
}

pub fn disable_kind(
    engine: &IMFMediaEngineEx,
    tracks: &[TrackInfo],
    kind: TrackKind,
) -> Result<(), String> {
    let mut changed = false;
    for track in tracks.iter().filter(|track| track.kind == kind) {
        changed = true;
        unsafe { engine.SetStreamSelection(track.index, false) }.map_err(|error| {
            format!(
                "cannot disable {} stream {}: {error}",
                kind.as_str(),
                track.index
            )
        })?;
    }
    if !changed {
        return Ok(());
    }
    unsafe { engine.ApplyStreamSelections() }
        .map_err(|error| format!("cannot apply stream selection: {error}"))?;
    Ok(())
}

fn guid_attribute(engine: &IMFMediaEngineEx, index: u32, attribute: &GUID) -> Option<GUID> {
    let mut value = unsafe { engine.GetStreamAttribute(index, attribute) }.ok()?;
    let result = unsafe { PropVariantToGUID(&value) }.ok();
    clear(&mut value);
    result
}

fn string_attribute(engine: &IMFMediaEngineEx, index: u32, attribute: &GUID) -> Option<String> {
    let mut value = unsafe { engine.GetStreamAttribute(index, attribute) }.ok()?;
    let result = unsafe { PropVariantToBSTR(&value) }
        .ok()
        .map(|text| text.to_string())
        .filter(|text| !text.trim().is_empty());
    clear(&mut value);
    result
}

fn u32_attribute(engine: &IMFMediaEngineEx, index: u32, attribute: &GUID) -> Option<u32> {
    let mut value = unsafe { engine.GetStreamAttribute(index, attribute) }.ok()?;
    let result = unsafe { PropVariantToUInt32(&value) }.ok();
    clear(&mut value);
    result
}

fn u64_attribute(engine: &IMFMediaEngineEx, index: u32, attribute: &GUID) -> Option<u64> {
    let mut value = unsafe { engine.GetStreamAttribute(index, attribute) }.ok()?;
    let result = unsafe { PropVariantToUInt64(&value) }.ok();
    clear(&mut value);
    result
}

fn clear(value: &mut PROPVARIANT) {
    unsafe {
        let _ = PropVariantClear(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(index: u32, kind: TrackKind) -> TrackInfo {
        TrackInfo {
            index,
            kind,
            language: None,
            label: String::new(),
            codec: None,
            selected: false,
            width: None,
            height: None,
            frame_rate: None,
            channels: None,
            sample_rate: None,
            bits_per_sample: None,
        }
    }

    #[test]
    fn mpv_track_mapping_uses_selection_ids_and_preserves_codec_metadata() {
        let dts = from_mpv(&json!({
            "id": 7,
            "src-id": 2,
            "type": "audio",
            "codec": "dts-hd",
            "lang": "eng",
            "title": "English DTS-HD MA",
            "selected": true,
            "demux-channel-count": 8,
            "demux-samplerate": 48000
        }))
        .unwrap();
        assert_eq!(dts.index, 7);
        assert_eq!(dts.id(), "audio:7");
        assert_eq!(dts.kind, TrackKind::Audio);
        assert_eq!(dts.codec.as_deref(), Some("dts-hd"));
        assert_eq!(dts.label, "English DTS-HD MA");
        assert_eq!(dts.channels, Some(8));
        assert_eq!(dts.sample_rate, Some(48000));
        assert!(dts.selected);
        assert!(dts.to_json()["external"] == false);

        let video = from_mpv(&json!({
            "id": 1,
            "type": "video",
            "codec": "hevc",
            "demux-w": 3840,
            "demux-h": 2160,
            "demux-fps": 23.976
        }))
        .unwrap();
        assert_eq!(video.width, Some(3840));
        assert_eq!(video.height, Some(2160));
        assert_eq!(video.frame_rate, Some(23.976));
        assert!(from_mpv(&json!({"id": 2, "type": "audio", "external": true})).is_some());
        assert!(from_mpv(&json!({"id": 2, "type": "attachment"})).is_none());
        assert!(from_mpv(&json!({"src-id": 2, "type": "audio"})).is_none());
    }

    #[test]
    fn mpv_track_ids_are_scoped_to_their_kind() {
        let tracks = [
            track(1, TrackKind::Video),
            track(1, TrackKind::Audio),
            track(1, TrackKind::Subtitle),
        ];
        for kind in [TrackKind::Video, TrackKind::Audio, TrackKind::Subtitle] {
            let selected =
                validate_embedded_selection(&tracks, &TrackRequest::Embedded(1), kind).unwrap();
            assert_eq!(selected.kind, kind);
            assert_eq!(selected.index, 1);
        }
    }

    #[test]
    fn mpv_selection_rejects_other_kinds_and_external_requests() {
        let tracks = [track(3, TrackKind::Audio), track(4, TrackKind::Subtitle)];
        assert!(
            validate_embedded_selection(&tracks, &TrackRequest::Embedded(3), TrackKind::Audio)
                .is_ok()
        );
        assert!(
            validate_embedded_selection(&tracks, &TrackRequest::Embedded(4), TrackKind::Audio)
                .is_err()
        );
        assert!(validate_embedded_selection(
            &tracks,
            &TrackRequest::External(0),
            TrackKind::Subtitle
        )
        .is_err());
    }

    #[test]
    fn embedded_selection_rejects_wrong_kinds_and_non_embedded_requests() {
        let tracks = [track(0, TrackKind::Audio), track(1, TrackKind::Subtitle)];
        assert!(
            validate_embedded_selection(&tracks, &TrackRequest::Embedded(1), TrackKind::Audio)
                .is_err()
        );
        assert!(validate_embedded_selection(
            &tracks,
            &TrackRequest::External(0),
            TrackKind::Subtitle
        )
        .is_err());
        assert!(
            validate_embedded_selection(&tracks, &TrackRequest::Off, TrackKind::Audio).is_err()
        );
        assert!(
            validate_embedded_selection(&tracks, &TrackRequest::Embedded(0), TrackKind::Audio)
                .is_ok()
        );
        assert!(
            validate_embedded_selection(&tracks, &TrackRequest::Embedded(9), TrackKind::Audio)
                .is_err()
        );
    }
}

fn codec_name(kind: TrackKind, subtype: GUID) -> String {
    let known = match kind {
        TrackKind::Audio if subtype == MFAudioFormat_AAC => Some("aac"),
        TrackKind::Audio
            if subtype == MFAudioFormat_Dolby_AC3 || subtype == MFAudioFormat_Dolby_AC3_SPDIF =>
        {
            Some("ac3")
        }
        TrackKind::Audio if subtype == MFAudioFormat_Dolby_DDPlus => Some("eac3"),
        TrackKind::Audio if subtype == MFAudioFormat_MP3 => Some("mp3"),
        TrackKind::Audio if subtype == MFAudioFormat_PCM => Some("pcm"),
        TrackKind::Video if subtype == MFVideoFormat_H264 || subtype == MFVideoFormat_H264_ES => {
            Some("h264")
        }
        TrackKind::Video if subtype == MFVideoFormat_HEVC || subtype == MFVideoFormat_HEVC_ES => {
            Some("hevc")
        }
        TrackKind::Video if subtype == MFVideoFormat_MP4V => Some("mpeg4"),
        TrackKind::Video if subtype == MFVideoFormat_WMV3 => Some("wmv3"),
        TrackKind::Subtitle if subtype == MFSubtitleFormat_SRT => Some("srt"),
        TrackKind::Subtitle if subtype == MFSubtitleFormat_WebVTT => Some("webvtt"),
        TrackKind::Subtitle if subtype == MFSubtitleFormat_TTML => Some("ttml"),
        TrackKind::Subtitle if subtype == MFSubtitleFormat_SSA => Some("ssa"),
        _ => None,
    };
    known.map(ToOwned::to_owned).unwrap_or_else(|| {
        format!(
            "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
            subtype.data1,
            subtype.data2,
            subtype.data3,
            subtype.data4[0],
            subtype.data4[1],
            subtype.data4[2],
            subtype.data4[3],
            subtype.data4[4],
            subtype.data4[5],
            subtype.data4[6],
            subtype.data4[7]
        )
    })
}

#[cfg(test)]
mod dolby_codec_tests {
    use super::*;

    #[test]
    fn dolby_formats_are_named_instead_of_exposing_windows_guids() {
        assert_eq!(codec_name(TrackKind::Audio, MFAudioFormat_Dolby_AC3), "ac3");
        assert_eq!(
            codec_name(TrackKind::Audio, MFAudioFormat_Dolby_AC3_SPDIF),
            "ac3"
        );
        assert_eq!(
            codec_name(TrackKind::Audio, MFAudioFormat_Dolby_DDPlus),
            "eac3"
        );
    }
}
