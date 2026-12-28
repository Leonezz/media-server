//! Deterministic ISO/IEC 23009-1 MPEG-DASH / LL-DASH MPD XML serializer.

use std::{collections::BTreeSet, fmt::Write};

use wire_codec::xml::{is_valid_xml_char, write_escaped, write_escaped_attribute};

use crate::{
    errors::{DashFormatError, DashFormatResult, NumberError},
    mpd::{MPD_NAMESPACE, Mpd},
    types::{
        AdaptationSet, AudioChannelConfiguration, AudioSamplingRate, ContentProtection,
        EventStream, InbandEventStream, PatternScope, Period, Representation, Role, SegmentBase,
        SegmentTemplate, ServiceDescription, UtcTiming, format_decimal, register_service_id,
    },
};

fn check_xml_str(context: &'static str, s: &str) -> DashFormatResult<()> {
    if !s.chars().all(is_valid_xml_char) {
        return Err(DashFormatError::InvalidXmlValue { context });
    }
    Ok(())
}

fn check_non_empty_xml_str(name: &'static str, value: &str) -> DashFormatResult<()> {
    check_xml_str(name, value)?;
    if value.trim().is_empty() {
        return Err(DashFormatError::InvalidAttribute {
            name,
            detail: "attribute must not be empty",
            byte_offset: None,
        });
    }
    Ok(())
}

fn check_unsigned_int(context: &'static str, value: u64) -> DashFormatResult<()> {
    if value > u64::from(u32::MAX) {
        return Err(DashFormatError::number(
            context,
            NumberError::UnsignedIntOverflow(value),
        ));
    }
    Ok(())
}

fn validate_content_protections(items: &[ContentProtection]) -> DashFormatResult<()> {
    for cp in items {
        check_non_empty_xml_str("ContentProtection@schemeIdUri", &cp.scheme_id_uri)?;
        if let Some(ref v) = cp.value {
            check_xml_str("ContentProtection@value", v)?;
        }
        if let Some(ref kid) = cp.default_kid {
            check_non_empty_xml_str("ContentProtection@cenc:default_KID", kid)?;
        }
        if let Some(ref pssh) = cp.pssh {
            check_xml_str("ContentProtection/cenc:pssh", pssh)?;
        }
    }
    Ok(())
}

fn validate_roles(roles: &[Role]) -> DashFormatResult<()> {
    for role in roles {
        check_non_empty_xml_str("Role@schemeIdUri", &role.scheme_id_uri)?;
        if let Some(ref v) = role.value {
            check_xml_str("Role@value", v)?;
        }
    }
    Ok(())
}

fn validate_inband_event_streams(streams: &[InbandEventStream]) -> DashFormatResult<()> {
    for stream in streams {
        check_non_empty_xml_str("InbandEventStream@schemeIdUri", &stream.scheme_id_uri)?;
        if let Some(ref v) = stream.value {
            check_xml_str("InbandEventStream@value", v)?;
        }
    }
    Ok(())
}

fn validate_event_streams(streams: &[EventStream]) -> DashFormatResult<()> {
    for es in streams {
        check_non_empty_xml_str("EventStream@schemeIdUri", &es.scheme_id_uri)?;
        if let Some(ref v) = es.value {
            check_xml_str("EventStream@value", v)?;
        }
        if let Some(ts) = es.timescale {
            if ts == 0 {
                return Err(DashFormatError::number(
                    "EventStream@timescale",
                    NumberError::Positive,
                ));
            }
            check_unsigned_int("EventStream@timescale", ts)?;
        }
        for ev in &es.events {
            if let Some(ref id) = ev.id {
                check_xml_str("Event@id", id)?;
            }
            if let Some(ref content) = ev.content {
                check_xml_str("Event", content)?;
            }
        }
    }
    Ok(())
}

fn validate_segment_base(sb: &SegmentBase) -> DashFormatResult<()> {
    if let Some(ts) = sb.timescale {
        if ts == 0 {
            return Err(DashFormatError::number(
                "SegmentBase@timescale",
                NumberError::Positive,
            ));
        }
        check_unsigned_int("SegmentBase@timescale", ts)?;
    }
    if let Some(br) = sb.index_range
        && br.start > br.end
    {
        return Err(DashFormatError::InvalidAttribute {
            name: "indexRange",
            detail: "byte range start must be <= end",
            byte_offset: None,
        });
    }
    if let Some(ref init) = sb.initialization {
        if let Some(ref url) = init.source_url {
            check_xml_str("Initialization@sourceURL", url)?;
        }
        if let Some(br) = init.range
            && br.start > br.end
        {
            return Err(DashFormatError::InvalidAttribute {
                name: "range",
                detail: "byte range start must be <= end",
                byte_offset: None,
            });
        }
    }
    Ok(())
}

fn mpd_uses_cenc(mpd: &Mpd) -> bool {
    mpd.periods.iter().any(|p| {
        p.adaptation_sets.iter().any(|a| {
            a.content_protections
                .iter()
                .any(|cp| cp.default_kid.is_some() || cp.pssh.is_some())
                || a.representations.iter().any(|r| {
                    r.content_protections
                        .iter()
                        .any(|cp| cp.default_kid.is_some() || cp.pssh.is_some())
                })
        })
    })
}

fn validate_segment_template(
    tpl: &SegmentTemplate,
    patterns: &mut PatternScope<'_>,
) -> DashFormatResult<()> {
    check_unsigned_int("SegmentTemplate@timescale", tpl.timescale)?;
    if tpl.k == Some(0) {
        return Err(DashFormatError::number(
            "SegmentTemplate@k",
            NumberError::Positive,
        ));
    }
    if tpl.timeline.is_empty() && !tpl.patterns.is_empty() {
        return Err(DashFormatError::InvalidAttribute {
            name: "SegmentTimeline",
            detail: "at least one S entry is required",
            byte_offset: None,
        });
    }
    for pattern in &tpl.patterns {
        patterns.register(pattern.id)?;
        if pattern.runs.is_empty() {
            return Err(DashFormatError::InvalidAttribute {
                name: "Pattern",
                detail: "at least one P entry is required",
                byte_offset: None,
            });
        }
        for run in &pattern.runs {
            run.validate()?;
        }
    }
    for entry in &tpl.timeline {
        entry.validate(patterns)?;
    }
    if let Some(duration) = tpl.duration {
        check_unsigned_int("SegmentTemplate@duration", duration)?;
    }
    if tpl.timescale == 0 {
        return Err(DashFormatError::number(
            "SegmentTemplate@timescale",
            NumberError::Positive,
        ));
    }
    if let Some(ato) = tpl.availability_time_offset
        && (!ato.is_finite() || ato < 0.0)
    {
        return Err(DashFormatError::number(
            "SegmentTemplate@availabilityTimeOffset",
            NumberError::NonNegative,
        ));
    }
    if let Some(ref init) = tpl.initialization {
        check_xml_str("SegmentTemplate@initialization", init)?;
    }
    if let Some(ref media) = tpl.media {
        check_xml_str("SegmentTemplate@media", media)?;
    }
    Ok(())
}

fn validate_rates(
    frame_rate: Option<&str>,
    sampling_rate: Option<AudioSamplingRate>,
) -> DashFormatResult<()> {
    if let Some(rate) = sampling_rate {
        rate.validate()?;
    }
    if let Some(fps) = frame_rate {
        check_xml_str("frameRate", fps)?;
    }
    Ok(())
}

fn validate_audio_channels(descriptors: &[AudioChannelConfiguration]) -> DashFormatResult<()> {
    for descriptor in descriptors {
        check_non_empty_xml_str(
            "AudioChannelConfiguration@schemeIdUri",
            &descriptor.scheme_id_uri,
        )?;
        if let Some(value) = &descriptor.value {
            check_xml_str("AudioChannelConfiguration@value", value)?;
        }
        if let Some(id) = &descriptor.id {
            check_xml_str("AudioChannelConfiguration@id", id)?;
        }
    }
    Ok(())
}

pub(crate) fn validate_mpd(mpd: &Mpd) -> DashFormatResult<()> {
    check_non_empty_xml_str("MPD@profiles", &mpd.profiles)?;
    if let Some(ref ast) = mpd.availability_start_time {
        check_xml_str("MPD@availabilityStartTime", ast)?;
    }
    if let Some(ref pt) = mpd.publish_time {
        check_xml_str("MPD@publishTime", pt)?;
    }
    if let Some(ref base) = mpd.base_url {
        check_xml_str("MPD/BaseURL", base)?;
    }
    let mut service_ids = BTreeSet::new();
    for sd in mpd.service_descriptions.iter().chain(
        mpd.periods
            .iter()
            .flat_map(|period| &period.service_descriptions),
    ) {
        register_service_id(&mut service_ids, sd.id)?;
        for scope in &sd.scopes {
            check_non_empty_xml_str("Scope@schemeIdUri", &scope.scheme_id_uri)?;
            if let Some(value) = &scope.value {
                check_xml_str("Scope@value", value)?;
            }
            if let Some(id) = &scope.id {
                check_xml_str("Scope@id", id)?;
            }
        }
        for latency in &sd.latencies {
            for (name, value) in [
                ("Latency@target", latency.target_ms),
                ("Latency@min", latency.min_ms),
                ("Latency@max", latency.max_ms),
            ] {
                if let Some(value) = value {
                    check_unsigned_int(name, value)?;
                }
            }
        }
    }
    for utc in &mpd.utc_timings {
        check_non_empty_xml_str("UTCTiming@schemeIdUri", &utc.scheme_id_uri)?;
        if let Some(ref v) = utc.value {
            check_xml_str("UTCTiming@value", v)?;
        }
    }
    for period in &mpd.periods {
        period.validate_template_timing()?;
        if let Some(ref id) = period.id {
            check_xml_str("Period@id", id)?;
        }
        if let Some(ref base) = period.base_url {
            check_xml_str("Period/BaseURL", base)?;
        }
        let mut period_patterns = PatternScope::default();
        if let Some(ref sb) = period.segment_base {
            validate_segment_base(sb)?;
        }
        if let Some(ref tpl) = period.segment_template {
            validate_segment_template(tpl, &mut period_patterns)?;
        }
        validate_event_streams(&period.event_streams)?;
        for aset in &period.adaptation_sets {
            if let Some(sap) = aset.start_with_sap {
                crate::types::validate_start_with_sap(sap)?;
            }
            validate_rates(aset.frame_rate.as_deref(), aset.audio_sampling_rate)?;
            validate_audio_channels(&aset.audio_channel_configurations)?;
            validate_content_protections(&aset.content_protections)?;
            validate_roles(&aset.roles)?;
            validate_inband_event_streams(&aset.inband_event_streams)?;
            if let Some(ref ct) = aset.content_type {
                check_xml_str("AdaptationSet@contentType", ct.as_str())?;
            }
            if let Some(ref mime) = aset.mime_type {
                check_xml_str("AdaptationSet@mimeType", mime)?;
            }
            if let Some(ref codecs) = aset.codecs {
                check_xml_str("AdaptationSet@codecs", codecs)?;
            }
            if let Some(ref lang) = aset.lang {
                check_xml_str("AdaptationSet@lang", lang)?;
            }
            if let Some(ref base) = aset.base_url {
                check_xml_str("AdaptationSet/BaseURL", base)?;
            }
            let mut adaptation_patterns = period_patterns.child();
            if let Some(ref sb) = aset.segment_base {
                validate_segment_base(sb)?;
            }
            if let Some(ref tpl) = aset.segment_template {
                validate_segment_template(tpl, &mut adaptation_patterns)?;
            }
            for rep in &aset.representations {
                check_xml_str("Representation@id", &rep.id)?;
                crate::types::validate_representation_id(&rep.id)?;
                check_unsigned_int("Representation@bandwidth", rep.bandwidth)?;
                validate_rates(rep.frame_rate.as_deref(), rep.audio_sampling_rate)?;
                validate_audio_channels(&rep.audio_channel_configurations)?;
                validate_content_protections(&rep.content_protections)?;
                validate_inband_event_streams(&rep.inband_event_streams)?;
                if let Some(ref codecs) = rep.codecs {
                    check_xml_str("Representation@codecs", codecs)?;
                }
                if let Some(ref mime) = rep.mime_type {
                    check_xml_str("Representation@mimeType", mime)?;
                }
                if let Some(ref base) = rep.base_url {
                    check_xml_str("Representation/BaseURL", base)?;
                }
                if let Some(ref sb) = rep.segment_base {
                    validate_segment_base(sb)?;
                }
                if let Some(ref tpl) = rep.segment_template {
                    validate_segment_template(tpl, &mut adaptation_patterns.child())?;
                }
            }
        }
    }
    Ok(())
}

pub fn render_mpd(mpd: &Mpd) -> DashFormatResult<String> {
    validate_mpd(mpd)?;
    let mut out = String::new();
    write_mpd(&mut out, mpd)?;
    Ok(out)
}

pub(crate) fn write_mpd<W: Write>(out: &mut W, mpd: &Mpd) -> std::fmt::Result {
    out.write_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n")?;
    let cenc_ns = if mpd_uses_cenc(mpd) {
        " xmlns:cenc=\"urn:mpeg:cenc:2013\""
    } else {
        ""
    };
    write!(
        out,
        "<MPD xmlns=\"{MPD_NAMESPACE}\"{cenc_ns} type=\"{}\" profiles=\"",
        mpd.mpd_type.as_str()
    )?;
    write_escaped_attribute(out, &mpd.profiles)?;
    write!(out, "\" minBufferTime=\"{}\"", mpd.min_buffer_time)?;

    if let Some(dur) = mpd.media_presentation_duration {
        write!(out, " mediaPresentationDuration=\"{dur}\"")?;
    }
    if let Some(ref ast) = mpd.availability_start_time {
        out.write_str(" availabilityStartTime=\"")?;
        write_escaped_attribute(out, ast)?;
        out.write_char('"')?;
    }
    if let Some(ref pt) = mpd.publish_time {
        out.write_str(" publishTime=\"")?;
        write_escaped_attribute(out, pt)?;
        out.write_char('"')?;
    }
    if let Some(mup) = mpd.minimum_update_period {
        write!(out, " minimumUpdatePeriod=\"{mup}\"")?;
    }
    if let Some(tsb) = mpd.time_shift_buffer_depth {
        write!(out, " timeShiftBufferDepth=\"{tsb}\"")?;
    }
    if let Some(spd) = mpd.suggested_presentation_delay {
        write!(out, " suggestedPresentationDelay=\"{spd}\"")?;
    }
    out.write_str(">\n")?;

    if let Some(ref base) = mpd.base_url {
        write_text_elem(out, "  ", "BaseURL", base)?;
    }
    for sd in &mpd.service_descriptions {
        write_service_description(out, "  ", sd)?;
    }
    // ISO/IEC 23009-1 MPDtype orders every Period before UTCTiming.
    for period in &mpd.periods {
        write_period(out, period)?;
    }
    for utc in &mpd.utc_timings {
        write_utc_timing(out, utc)?;
    }

    out.write_str("</MPD>\n")
}

fn write_service_description<W: Write>(
    out: &mut W,
    indent: &str,
    sd: &ServiceDescription,
) -> std::fmt::Result {
    write!(out, "{indent}<ServiceDescription id=\"{}\"", sd.id)?;
    if sd.scopes.is_empty() && sd.latencies.is_empty() {
        return out.write_str("/>\n");
    }
    out.write_str(">\n")?;
    for scope in &sd.scopes {
        write!(out, "{indent}  <Scope")?;
        write_descriptor(
            out,
            &scope.scheme_id_uri,
            scope.value.as_deref(),
            scope.id.as_deref(),
        )?;
    }
    for lat in &sd.latencies {
        write!(out, "{indent}  <Latency")?;
        if let Some(id) = lat.reference_id {
            write!(out, " referenceId=\"{id}\"")?;
        }
        if let Some(t) = lat.target_ms {
            write!(out, " target=\"{t}\"")?;
        }
        if let Some(min) = lat.min_ms {
            write!(out, " min=\"{min}\"")?;
        }
        if let Some(max) = lat.max_ms {
            write!(out, " max=\"{max}\"")?;
        }
        out.write_str("/>\n")?;
    }
    writeln!(out, "{indent}</ServiceDescription>")
}

fn write_utc_timing<W: Write>(out: &mut W, utc: &UtcTiming) -> std::fmt::Result {
    out.write_str("  <UTCTiming schemeIdUri=\"")?;
    write_escaped_attribute(out, &utc.scheme_id_uri)?;
    out.write_char('"')?;
    if let Some(ref v) = utc.value {
        out.write_str(" value=\"")?;
        write_escaped_attribute(out, v)?;
        out.write_char('"')?;
    }
    out.write_str("/>\n")
}

fn write_period<W: Write>(out: &mut W, period: &Period) -> std::fmt::Result {
    out.write_str("  <Period")?;
    if let Some(ref id) = period.id {
        out.write_str(" id=\"")?;
        write_escaped_attribute(out, id)?;
        out.write_char('"')?;
    }
    if let Some(start) = period.start {
        write!(out, " start=\"{start}\"")?;
    }
    if let Some(dur) = period.duration {
        write!(out, " duration=\"{dur}\"")?;
    }
    out.write_str(">\n")?;
    if let Some(ref base) = period.base_url {
        write_text_elem(out, "    ", "BaseURL", base)?;
    }
    if let Some(ref sb) = period.segment_base {
        write_segment_base(out, "    ", sb)?;
    }
    if let Some(ref tpl) = period.segment_template {
        write_segment_template(out, "    ", tpl)?;
    }
    for sd in &period.service_descriptions {
        write_service_description(out, "    ", sd)?;
    }
    for es in &period.event_streams {
        write_event_stream(out, "    ", es)?;
    }
    for aset in &period.adaptation_sets {
        write_adaptation_set(out, aset)?;
    }
    out.write_str("  </Period>\n")
}

fn write_rates<W: Write>(
    out: &mut W,
    frame_rate: Option<&str>,
    sampling_rate: Option<AudioSamplingRate>,
) -> std::fmt::Result {
    if let Some(fps) = frame_rate {
        out.write_str(" frameRate=\"")?;
        write_escaped_attribute(out, fps)?;
        out.write_char('"')?;
    }
    if let Some(sr) = sampling_rate {
        write!(out, " audioSamplingRate=\"{sr}\"")?;
    }
    Ok(())
}

fn write_descriptor<W: Write>(
    out: &mut W,
    scheme_id_uri: &str,
    value: Option<&str>,
    id: Option<&str>,
) -> std::fmt::Result {
    out.write_str(" schemeIdUri=\"")?;
    write_escaped_attribute(out, scheme_id_uri)?;
    out.write_char('"')?;
    if let Some(value) = value {
        out.write_str(" value=\"")?;
        write_escaped_attribute(out, value)?;
        out.write_char('"')?;
    }
    if let Some(id) = id {
        out.write_str(" id=\"")?;
        write_escaped_attribute(out, id)?;
        out.write_char('"')?;
    }
    out.write_str("/>\n")
}

fn write_audio_channels<W: Write>(
    out: &mut W,
    indent: &str,
    descriptors: &[AudioChannelConfiguration],
) -> std::fmt::Result {
    for descriptor in descriptors {
        write!(out, "{indent}<AudioChannelConfiguration")?;
        write_descriptor(
            out,
            &descriptor.scheme_id_uri,
            descriptor.value.as_deref(),
            descriptor.id.as_deref(),
        )?;
    }
    Ok(())
}

fn write_adaptation_set<W: Write>(out: &mut W, aset: &AdaptationSet) -> std::fmt::Result {
    out.write_str("    <AdaptationSet")?;
    if let Some(id) = aset.id {
        write!(out, " id=\"{id}\"")?;
    }
    if let Some(ref ct) = aset.content_type {
        out.write_str(" contentType=\"")?;
        write_escaped_attribute(out, ct.as_str())?;
        out.write_char('"')?;
    }
    if let Some(ref mime) = aset.mime_type {
        out.write_str(" mimeType=\"")?;
        write_escaped_attribute(out, mime)?;
        out.write_char('"')?;
    }
    if let Some(ref codecs) = aset.codecs {
        out.write_str(" codecs=\"")?;
        write_escaped_attribute(out, codecs)?;
        out.write_char('"')?;
    }
    write_rates(out, aset.frame_rate.as_deref(), aset.audio_sampling_rate)?;
    if let Some(align) = aset.segment_alignment {
        write!(out, " segmentAlignment=\"{align}\"")?;
    }
    if let Some(sap) = aset.start_with_sap {
        write!(out, " startWithSAP=\"{sap}\"")?;
    }
    if let Some(ref lang) = aset.lang {
        out.write_str(" lang=\"")?;
        write_escaped_attribute(out, lang)?;
        out.write_char('"')?;
    }
    out.write_str(">\n")?;
    write_audio_channels(out, "      ", &aset.audio_channel_configurations)?;
    write_content_protections(out, "      ", &aset.content_protections)?;
    write_roles(out, "      ", &aset.roles)?;
    write_inband_event_streams(out, "      ", &aset.inband_event_streams)?;
    if let Some(ref base) = aset.base_url {
        write_text_elem(out, "      ", "BaseURL", base)?;
    }
    if let Some(ref sb) = aset.segment_base {
        write_segment_base(out, "      ", sb)?;
    }
    if let Some(ref tpl) = aset.segment_template {
        write_segment_template(out, "      ", tpl)?;
    }
    for rep in &aset.representations {
        write_representation(out, rep)?;
    }
    out.write_str("    </AdaptationSet>\n")
}

fn write_representation<W: Write>(out: &mut W, rep: &Representation) -> std::fmt::Result {
    out.write_str("      <Representation id=\"")?;
    write_escaped_attribute(out, &rep.id)?;
    write!(out, "\" bandwidth=\"{}\"", rep.bandwidth)?;
    if let Some(ref codecs) = rep.codecs {
        out.write_str(" codecs=\"")?;
        write_escaped_attribute(out, codecs)?;
        out.write_char('"')?;
    }
    if let Some(ref mime) = rep.mime_type {
        out.write_str(" mimeType=\"")?;
        write_escaped_attribute(out, mime)?;
        out.write_char('"')?;
    }
    if let Some(w) = rep.width {
        write!(out, " width=\"{w}\"")?;
    }
    if let Some(h) = rep.height {
        write!(out, " height=\"{h}\"")?;
    }
    write_rates(out, rep.frame_rate.as_deref(), rep.audio_sampling_rate)?;

    let has_children = !rep.audio_channel_configurations.is_empty()
        || !rep.content_protections.is_empty()
        || !rep.inband_event_streams.is_empty()
        || rep.base_url.is_some()
        || rep.segment_base.is_some()
        || rep.segment_template.is_some();
    if !has_children {
        return out.write_str("/>\n");
    }
    out.write_str(">\n")?;
    write_audio_channels(out, "        ", &rep.audio_channel_configurations)?;
    write_content_protections(out, "        ", &rep.content_protections)?;
    write_inband_event_streams(out, "        ", &rep.inband_event_streams)?;
    if let Some(ref base) = rep.base_url {
        write_text_elem(out, "        ", "BaseURL", base)?;
    }
    if let Some(ref sb) = rep.segment_base {
        write_segment_base(out, "        ", sb)?;
    }
    if let Some(ref tpl) = rep.segment_template {
        write_segment_template(out, "        ", tpl)?;
    }
    out.write_str("      </Representation>\n")
}

fn write_content_protections<W: Write>(
    out: &mut W,
    indent: &str,
    items: &[ContentProtection],
) -> std::fmt::Result {
    for cp in items {
        write!(out, "{indent}<ContentProtection schemeIdUri=\"")?;
        write_escaped_attribute(out, &cp.scheme_id_uri)?;
        out.write_char('"')?;
        if let Some(ref v) = cp.value {
            out.write_str(" value=\"")?;
            write_escaped_attribute(out, v)?;
            out.write_char('"')?;
        }
        if let Some(ref kid) = cp.default_kid {
            out.write_str(" cenc:default_KID=\"")?;
            write_escaped_attribute(out, kid)?;
            out.write_char('"')?;
        }
        if let Some(ref pssh) = cp.pssh {
            out.write_str(">\n")?;
            write!(out, "{indent}  <cenc:pssh>")?;
            write_escaped(out, pssh)?;
            out.write_str("</cenc:pssh>\n")?;
            writeln!(out, "{indent}</ContentProtection>")?;
        } else {
            out.write_str("/>\n")?;
        }
    }
    Ok(())
}

fn write_roles<W: Write>(out: &mut W, indent: &str, roles: &[Role]) -> std::fmt::Result {
    for role in roles {
        write!(out, "{indent}<Role schemeIdUri=\"")?;
        write_escaped_attribute(out, &role.scheme_id_uri)?;
        out.write_char('"')?;
        if let Some(ref v) = role.value {
            out.write_str(" value=\"")?;
            write_escaped_attribute(out, v)?;
            out.write_char('"')?;
        }
        out.write_str("/>\n")?;
    }
    Ok(())
}

fn write_inband_event_streams<W: Write>(
    out: &mut W,
    indent: &str,
    streams: &[InbandEventStream],
) -> std::fmt::Result {
    for stream in streams {
        write!(out, "{indent}<InbandEventStream schemeIdUri=\"")?;
        write_escaped_attribute(out, &stream.scheme_id_uri)?;
        out.write_char('"')?;
        if let Some(ref v) = stream.value {
            out.write_str(" value=\"")?;
            write_escaped_attribute(out, v)?;
            out.write_char('"')?;
        }
        out.write_str("/>\n")?;
    }
    Ok(())
}

fn write_event_stream<W: Write>(out: &mut W, indent: &str, es: &EventStream) -> std::fmt::Result {
    write!(out, "{indent}<EventStream schemeIdUri=\"")?;
    write_escaped_attribute(out, &es.scheme_id_uri)?;
    out.write_char('"')?;
    if let Some(ref v) = es.value {
        out.write_str(" value=\"")?;
        write_escaped_attribute(out, v)?;
        out.write_char('"')?;
    }
    if let Some(ts) = es.timescale {
        write!(out, " timescale=\"{ts}\"")?;
    }
    if es.events.is_empty() {
        return out.write_str("/>\n");
    }
    out.write_str(">\n")?;
    for ev in &es.events {
        write!(out, "{indent}  <Event")?;
        if let Some(ref id) = ev.id {
            out.write_str(" id=\"")?;
            write_escaped_attribute(out, id)?;
            out.write_char('"')?;
        }
        if let Some(pt) = ev.presentation_time {
            write!(out, " presentationTime=\"{pt}\"")?;
        }
        if let Some(dur) = ev.duration {
            write!(out, " duration=\"{dur}\"")?;
        }
        if let Some(ref content) = ev.content {
            out.write_char('>')?;
            write_escaped(out, content)?;
            out.write_str("</Event>\n")?;
        } else {
            out.write_str("/>\n")?;
        }
    }
    writeln!(out, "{indent}</EventStream>")
}

fn write_segment_base<W: Write>(out: &mut W, indent: &str, sb: &SegmentBase) -> std::fmt::Result {
    write!(out, "{indent}<SegmentBase")?;
    if let Some(ts) = sb.timescale {
        write!(out, " timescale=\"{ts}\"")?;
    }
    if let Some(pto) = sb.presentation_time_offset {
        write!(out, " presentationTimeOffset=\"{pto}\"")?;
    }
    if let Some(ir) = sb.index_range {
        write!(out, " indexRange=\"{ir}\"")?;
    }
    if let Some(exact) = sb.index_range_exact {
        write!(out, " indexRangeExact=\"{exact}\"")?;
    }
    let Some(ref init) = sb.initialization else {
        return out.write_str("/>\n");
    };
    out.write_str(">\n")?;
    write!(out, "{indent}  <Initialization")?;
    if let Some(ref url) = init.source_url {
        out.write_str(" sourceURL=\"")?;
        write_escaped_attribute(out, url)?;
        out.write_char('"')?;
    }
    if let Some(range) = init.range {
        write!(out, " range=\"{range}\"")?;
    }
    out.write_str("/>\n")?;
    writeln!(out, "{indent}</SegmentBase>")
}

fn write_segment_template<W: Write>(
    out: &mut W,
    indent: &str,
    tpl: &SegmentTemplate,
) -> std::fmt::Result {
    write!(out, "{indent}<SegmentTemplate")?;
    if tpl.explicit_timescale().is_some() {
        write!(out, " timescale=\"{}\"", tpl.timescale)?;
    }
    if tpl.explicit_start_number().is_some() {
        write!(out, " startNumber=\"{}\"", tpl.start_number)?;
    }
    if let Some(dur) = tpl.duration {
        write!(out, " duration=\"{dur}\"")?;
    }
    if let Some(k) = tpl.k {
        write!(out, " k=\"{k}\"")?;
    }
    if let Some(n) = tpl.end_number {
        write!(out, " endNumber=\"{n}\"")?;
    }
    if let Some(n) = tpl.end_sub_number {
        write!(out, " endSubNumber=\"{n}\"")?;
    }
    if let Some(ref init) = tpl.initialization {
        out.write_str(" initialization=\"")?;
        write_escaped_attribute(out, init)?;
        out.write_char('"')?;
    }
    if let Some(ref media) = tpl.media {
        out.write_str(" media=\"")?;
        write_escaped_attribute(out, media)?;
        out.write_char('"')?;
    }
    if let Some(pto) = tpl.presentation_time_offset {
        write!(out, " presentationTimeOffset=\"{pto}\"")?;
    }
    if let Some(ato) = tpl.availability_time_offset {
        write!(out, " availabilityTimeOffset=\"{}\"", format_decimal(ato))?;
    }
    if let Some(atc) = tpl.availability_time_complete {
        write!(out, " availabilityTimeComplete=\"{atc}\"")?;
    }
    if tpl.timeline.is_empty() {
        return out.write_str("/>\n");
    }
    writeln!(out, ">")?;
    writeln!(out, "{indent}  <SegmentTimeline>")?;
    for pattern in &tpl.patterns {
        writeln!(out, "{indent}    <Pattern id=\"{}\">", pattern.id)?;
        for run in &pattern.runs {
            write!(out, "{indent}      <P")?;
            if let Some(d) = run.d {
                write!(out, " d=\"{d}\"")?;
            }
            if let Some(r) = run.r {
                write!(out, " r=\"{r}\"")?;
            }
            if let Some(k) = run.k {
                write!(out, " k=\"{k}\"")?;
            }
            if let Some(ssp) = run.ssp {
                write!(out, " ssp=\"{ssp}\"")?;
            }
            out.write_str("/>\n")?;
        }
        writeln!(out, "{indent}    </Pattern>")?;
    }
    for entry in &tpl.timeline {
        write!(out, "{indent}    <S")?;
        if let Some(t) = entry.t {
            write!(out, " t=\"{t}\"")?;
        }
        if let Some(n) = entry.n {
            write!(out, " n=\"{n}\"")?;
        }
        if let Some(d) = entry.d {
            write!(out, " d=\"{d}\"")?;
        }
        if let Some(r) = entry.r {
            write!(out, " r=\"{r}\"")?;
        }
        if let Some(k) = entry.k {
            write!(out, " k=\"{k}\"")?;
        }
        if let Some(p) = entry.p {
            write!(out, " p=\"{p}\"")?;
        }
        if let Some(p_e) = entry.p_e {
            write!(out, " pE=\"{p_e}\"")?;
        }
        if let Some(ssp) = entry.ssp {
            write!(out, " ssp=\"{ssp}\"")?;
        }
        out.write_str("/>\n")?;
    }
    writeln!(out, "{indent}  </SegmentTimeline>")?;
    writeln!(out, "{indent}</SegmentTemplate>")
}

fn write_text_elem<W: Write>(out: &mut W, indent: &str, tag: &str, text: &str) -> std::fmt::Result {
    write!(out, "{indent}<{tag}>")?;
    write_escaped(out, text)?;
    writeln!(out, "</{tag}>")
}

#[test]
fn initialization_source_url_escapes_attribute_delimiters_and_whitespace() {
    let sb = SegmentBase {
        initialization: Some(crate::types::SegmentInitialization {
            source_url: Some("a\"b&c<d\t\n\r".into()),
            range: None,
        }),
        ..Default::default()
    };
    let mut xml = String::new();
    write_segment_base(&mut xml, "", &sb).unwrap();
    assert!(
        xml.contains(r#"sourceURL="a&quot;b&amp;c&lt;d&#x9;&#xA;&#xD;""#),
        "{xml}"
    );
}
