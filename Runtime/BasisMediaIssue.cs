using System;
using System.Text.RegularExpressions;

/// <summary>Why a source plays without its picture or its sound, badly, or not at all. A higher value outranks a lower one.</summary>
public enum BasisMediaIssueKind : byte
{
    None = 0,
    TooSlow,
    Sound,
    Picture,
    TooLarge,
    DecoderLeftOut,
    LibraryMissing,
    Container,
}

/// <summary>The engine's reason (its CodecRefused and Error details) as something a viewer can act on.</summary>
public static class BasisMediaIssue
{
    /// <summary>The engine reports falling behind at most every 5 s; one alone can be a seek or a busy moment.</summary>
    public const int SlowReports = 3;

    public static BasisMediaIssueKind Classify(string detail)
    {
        if (string.IsNullOrEmpty(detail))
        {
            return BasisMediaIssueKind.None;
        }
        bool Has(string part) => detail.Contains(part, StringComparison.OrdinalIgnoreCase);
        if (Has("unrecognised container"))
        {
            return BasisMediaIssueKind.Container;
        }
        if (Has("system FFmpeg not found"))
        {
            return BasisMediaIssueKind.LibraryMissing;
        }
        if (Has("software decode routes accept"))
        {
            return BasisMediaIssueKind.TooLarge;
        }
        if (Has("libavcodec") && Has(" has no "))
        {
            return BasisMediaIssueKind.DecoderLeftOut;
        }
        if (Has("audio "))
        {
            return BasisMediaIssueKind.Sound;
        }
        if (Has("video ") || Has("video codec"))
        {
            return BasisMediaIssueKind.Picture;
        }
        return BasisMediaIssueKind.None;
    }

    /// <summary>The format the reason names ("H.265", "mp4v"), or empty.</summary>
    public static string Format(string detail)
    {
        if (string.IsNullOrEmpty(detail))
        {
            return string.Empty;
        }
        var quoted = QuotedName.Match(detail);
        if (quoted.Success)
        {
            return quoted.Groups[1].Value;
        }
        var name = KnownName.Match(detail);
        if (!name.Success)
        {
            return string.Empty;
        }
        string codec = name.Value.ToUpperInvariant() switch
        {
            "H264" => "H.264",
            "H265" or "HEVC" => "H.265",
            var other => other,
        };
        if (detail.Contains("8 or 10 bits", StringComparison.Ordinal) || detail.Contains("no 8-bit 4:2:0", StringComparison.Ordinal))
        {
            codec += " (10-bit / 4:4:4)";
        }
        return codec;
    }

    public static string Key(BasisMediaIssueKind kind) => kind switch
    {
        BasisMediaIssueKind.TooSlow => "mediaPlayer.issue.tooSlow",
        BasisMediaIssueKind.Sound => "mediaPlayer.issue.sound",
        BasisMediaIssueKind.Picture => "mediaPlayer.issue.picture",
        BasisMediaIssueKind.TooLarge => "mediaPlayer.issue.tooLarge",
        BasisMediaIssueKind.DecoderLeftOut => "mediaPlayer.issue.decoderLeftOut",
        BasisMediaIssueKind.LibraryMissing => "mediaPlayer.issue.libraryMissing",
        BasisMediaIssueKind.Container => "mediaPlayer.issue.container",
        _ => string.Empty,
    };

    private static readonly Regex QuotedName = new Regex("codec '([^']{1,24})'", RegexOptions.CultureInvariant);
    private static readonly Regex KnownName = new Regex("H\\.?26[45]|HEVC|VP[89]|AV1|AAC|MP3|Opus|Vorbis|FLAC|ALAC|AC-3|DTS", RegexOptions.IgnoreCase | RegexOptions.CultureInvariant);
}
