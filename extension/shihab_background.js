"use strict";

const SHIHAB_BRIDGE_BASE_URL = "http://127.0.0.1:45779";
const MEHEDI_NATIVE_HOST_NAME = "com.shihab.mehedi.idm";
const SHIHAB_UPDATE_RELEASES_WEB_URL = "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases";
const SHIHAB_UPDATE_LATEST_WEB_URL = "https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/latest";
const SHIHAB_PINNED_RELEASE_URL_RX = /^https:\/\/github\.com\/sshihabb007\/MHS-DOWNLOAD-MANAGER(?:-RUST-)?\/releases(\/|$)/i;
const SHIHAB_SENSITIVE_POST_KEY_RX = /(?:^|[_\-\[\].])(?:pass(?:word)?|pwd|otp|cvv|cvc|card|ccnum|secret|pin|ssn)(?:$|[_\-\[\].])/i;
const SHIHAB_UPDATE_STORAGE_KEY = "shihabUpdateNoticeState";
const SHIHAB_UPDATE_CHECK_INTERVAL_MS = 6 * 60 * 60 * 1000;
const SHIHAB_DEFAULT_EXTENSIONS = "3GP 7Z AAC ACE AIF APK ARJ ASF AVI BIN BZ2 EXE GZ GZIP IMG ISO LZH M4A M4V MKV MOV MP3 MP4 MPA MPE MPEG MPG MSI MSU OGG OGV PDF PLJ PPS PPT PPTX QT R0* R1* RA RAR RM RMVB SEA SIT SITX TAR TIF TIFF TORRENT WAV WEBM WMA WMV XZ Z ZIP";
const SHIHAB_UTF8_DECODER = new TextDecoder("utf-8", { fatal: false });
const SHIHAB_UTF8_ENCODER = new TextEncoder();
const SHIHAB_MAX_BATCH_PAYLOAD_BYTES = Math.floor(3.5 * 1024 * 1024);
const SHIHAB_SESSION_BRIDGE_TOKEN_KEY = "shihabBridgeAuthToken";
const SHIHAB_GLOBAL_MAX_STREAMS = 1500;
const SHIHAB_MAX_EXPANDED_HLS_PER_TAB = 60;
const SHIHAB_MAX_OBSERVED_URLS_PER_TAB = 250;
const SHIHAB_PROBE_MAX_CONCURRENCY = 2;
const SHIHAB_PROBE_MAX_QUEUED_PER_TAB = 12;
const SHIHAB_EXTENSION_BOOT_MS = Date.now();
const SHIHAB_OBSERVED_NETWORK_RESPONSE_MAX = 500;
const SHIHAB_OBSERVED_NETWORK_RESPONSE_TTL_MS = 120000;
const shihabObservedNetworkResponseUrls = new Map();
let shihabWebRequestHeadersListenerActive = false;
const SHIHAB_DIRECT_DOWNLOAD_FILE_EXTS = new Set([
  "zip", "rar", "7z", "tar", "gz", "gzip", "bz2", "xz", "z", "cab", "arj", "lzh", "ace",
  "iso", "img", "bin", "exe", "msi", "msu", "apk", "dmg", "deb", "rpm",
  "mp4", "mkv", "webm", "mov", "avi", "wmv", "flv", "m4v", "3gp", "mpg", "mpeg", "ogv", "qt", "rm", "rmvb", "asf",
  "mp3", "m4a", "aac", "flac", "wav", "ogg", "opus", "wma", "aif",
  "pdf", "torrent"
]);

const SHIHAB_KNOWN_VIDEO_CDN_SUFFIXES = [
  "googlevideo.com",
  "fbcdn.net",
  "cdninstagram.com",
  "twimg.com",
  "vimeocdn.com",
  "tiktokcdn.com",
  "tiktokcdn-us.com",
  "tiktokcdn-eu.com",
  "tiktokv.com",
  "licdn.com",
  "akamaihd.net",
  "cloudfront.net",
  "redd.it",
  "redditmedia.com",
  "drive.usercontent.google.com",
  "googleusercontent.com",
  "jwpcdn.com",
  "jwcdn.com",
  "brightcovecdn.com",
  "wistia.com",
  "wistia.net",
  "dmcdn.net",
  "ttvnw.net",
  "bilivideo.com"
];

const SHIHAB_TWO_LABEL_PUBLIC_SUFFIXES = new Set([
  "co.uk", "org.uk", "ac.uk", "gov.uk",
  "com.au", "net.au", "org.au", "edu.au",
  "co.jp", "ne.jp", "or.jp", "ac.jp",
  "com.br", "net.br", "org.br",
  "com.mx", "co.in", "net.in", "org.in",
  "com.cn", "net.cn", "org.cn",
  "co.kr", "com.tw", "com.sg", "com.hk",
  "co.nz", "co.za", "com.tr", "com.ar",
  "com.bd", "co.id", "com.my", "com.pk",
  "com.ph", "com.vn", "co.th", "com.ng",
  "com.eg", "com.sa", "com.ua", "com.pl"
]);

const MEHEDI_MIME_EXT_TABLE = {
  "video/x-matroska": "mkv",
  "video/matroska": "mkv",
  "video/mp4": "mp4",
  "video/webm": "webm",
  "video/quicktime": "mov",
  "video/x-msvideo": "avi",
  "video/x-ms-wmv": "wmv",
  "video/x-flv": "flv",
  "audio/mpeg": "mp3",
  "audio/mp4": "m4a",
  "audio/x-m4a": "m4a",
  "audio/wav": "wav",
  "audio/flac": "flac",
  "audio/ogg": "ogg",
  "application/zip": "zip",
  "application/x-zip-compressed": "zip",
  "application/x-rar-compressed": "rar",
  "application/vnd.rar": "rar",
  "application/x-7z-compressed": "7z",
  "application/gzip": "gz",
  "application/x-gzip": "gz",
  "application/x-bzip2": "bz2",
  "application/x-xz": "xz",
  "application/x-tar": "tar",
  "application/x-iso9660-image": "iso",
  "application/vnd.android.package-archive": "apk",
  "application/x-msdownload": "exe",
  "application/x-msi": "msi"
};

const SHIHAB_GENERIC_CDN_NAME_SET = new Set([
  "video", "videoplayback", "playback", "media", "master", "index", "playlist",
  "chunklist", "manifest", "stream", "download", "file", "watch", "reel", "reels",
  "audio", "clip", "mhs video", "mhs_video", "instagram", "instagram video",
  "facebook", "facebook video", "youtube", "youtube video"
]);

const SHIHAB_CONTAINER_BOX_TYPES = new Set([
  "moov", "trak", "mdia", "minf", "stbl", "edts", "dinf", "mvex"
]);

const SHIHAB_DIRECT_MEDIA_EXTS = new Set([
  "mp4", "mkv", "webm", "mov", "m4v", "flv", "avi", "3gp", "ogv",
  "mp3", "m4a", "aac", "flac", "wav", "ogg", "opus"
]);

const SHIHAB_AUDIO_CANDIDATE_EXTS = new Set([
  "mp3", "m4a", "aac", "ogg", "opus", "wav"
]);

const SHIHAB_FAST_REJECT_MIMES = new Set([
  "text/html",
  "text/css",
  "application/javascript",
  "text/javascript",
  "application/json",
  "application/xhtml+xml"
]);

// Complete YouTube itag lookup for plain unencrypted HTTP streams
const SHIHAB_YOUTUBE_ITAG_MAP = {
  18: { mehediRes: "360p", shihabRole: "progressive", mehediExt: "mp4" },
  22: { mehediRes: "720p", shihabRole: "progressive", mehediExt: "mp4" },
  37: { mehediRes: "1080p", shihabRole: "progressive", mehediExt: "mp4" },
  59: { mehediRes: "480p", shihabRole: "progressive", mehediExt: "mp4" },
  78: { mehediRes: "480p", shihabRole: "progressive", mehediExt: "mp4" },
  133: { mehediRes: "240p", shihabRole: "video_only", mehediExt: "mp4" },
  134: { mehediRes: "360p", shihabRole: "video_only", mehediExt: "mp4" },
  135: { mehediRes: "480p", shihabRole: "video_only", mehediExt: "mp4" },
  136: { mehediRes: "720p", shihabRole: "video_only", mehediExt: "mp4" },
  137: { mehediRes: "1080p", shihabRole: "video_only", mehediExt: "mp4" },
  138: { mehediRes: "2160p", shihabRole: "video_only", mehediExt: "mp4" },
  160: { mehediRes: "144p", shihabRole: "video_only", mehediExt: "mp4" },
  264: { mehediRes: "1440p", shihabRole: "video_only", mehediExt: "mp4" },
  266: { mehediRes: "2160p", shihabRole: "video_only", mehediExt: "mp4" },
  298: { mehediRes: "720p", shihabRole: "video_only", mehediExt: "mp4" },
  299: { mehediRes: "1080p", shihabRole: "video_only", mehediExt: "mp4" },
  242: { mehediRes: "240p", shihabRole: "video_only", mehediExt: "webm" },
  243: { mehediRes: "360p", shihabRole: "video_only", mehediExt: "webm" },
  244: { mehediRes: "480p", shihabRole: "video_only", mehediExt: "webm" },
  247: { mehediRes: "720p", shihabRole: "video_only", mehediExt: "webm" },
  248: { mehediRes: "1080p", shihabRole: "video_only", mehediExt: "webm" },
  271: { mehediRes: "1440p", shihabRole: "video_only", mehediExt: "webm" },
  278: { mehediRes: "144p", shihabRole: "video_only", mehediExt: "webm" },
  302: { mehediRes: "720p", shihabRole: "video_only", mehediExt: "webm" },
  303: { mehediRes: "1080p", shihabRole: "video_only", mehediExt: "webm" },
  308: { mehediRes: "1440p", shihabRole: "video_only", mehediExt: "webm" },
  313: { mehediRes: "2160p", shihabRole: "video_only", mehediExt: "webm" },
  315: { mehediRes: "2160p", shihabRole: "video_only", mehediExt: "webm" },
  394: { mehediRes: "144p", shihabRole: "video_only", mehediExt: "mp4" },
  395: { mehediRes: "240p", shihabRole: "video_only", mehediExt: "mp4" },
  396: { mehediRes: "360p", shihabRole: "video_only", mehediExt: "mp4" },
  397: { mehediRes: "480p", shihabRole: "video_only", mehediExt: "mp4" },
  398: { mehediRes: "720p", shihabRole: "video_only", mehediExt: "mp4" },
  399: { mehediRes: "1080p", shihabRole: "video_only", mehediExt: "mp4" },
  400: { mehediRes: "1440p", shihabRole: "video_only", mehediExt: "mp4" },
  401: { mehediRes: "2160p", shihabRole: "video_only", mehediExt: "mp4" },
  139: { mehediRes: "48kbps", shihabRole: "audio", mehediExt: "m4a" },
  140: { mehediRes: "128kbps", shihabRole: "audio", mehediExt: "m4a" },
  141: { mehediRes: "256kbps", shihabRole: "audio", mehediExt: "m4a" },
  249: { mehediRes: "50kbps", shihabRole: "audio", mehediExt: "webm" },
  250: { mehediRes: "70kbps", shihabRole: "audio", mehediExt: "webm" },
  251: { mehediRes: "160kbps", shihabRole: "audio", mehediExt: "webm" },
  599: { mehediRes: "32kbps", shihabRole: "audio", mehediExt: "m4a" },
  600: { mehediRes: "35kbps", shihabRole: "audio", mehediExt: "webm" }
};

const shihabRuntimeState = {
  mehediDesktopOnline: false,
  shihabLastBridgeVersion: "",
  shihabLastConfigSyncMs: 0,
  shihabIntegrationEnabled: true,
  mehediShowVideoPanel: true,
  shihabPanelMiniMode: false,
  mehediPanelSkipAutoStart: false,
  shihabPreventKey: "Alt",
  mehediForceKey: "Ins",
  shihabMinVideoSizeKb: 250,
  shihabCaptureOpenedFiles: false,
  mehediCaptureMinSizeKb: 0,
  mehediCaptureExtensionsSet: new Set(),
  shihabCaptureWildcardRegexes: [],
  shihabExcludedPatterns: ["localhost", "127.0.0.1", "*.local"],
  mehediExcludedAddressPatterns: [],
  shihabCompiledExcludedHostRegexes: [],
  mehediCompiledExcludedAddressRegexes: [],
  shihabLastCompiledHostPatternsKey: "",
  shihabLastCompiledAddressPatternsKey: "",
  mehediAltBypassUntilMsByTab: new Map(),
  shihabForceCaptureUntilMsByTab: new Map(),
  mehediDetectedStreamsByTab: new Map(),
  shihabRequestHeadersByUrl: new Map(),
  mehediResponseMetaByUrl: new Map(),
  mehediContainerProbeCache: new Map(),
  shihabExpandedHlsUrlsByTab: new Map(),
  shihabHlsExpandingInFlight: new Set(),
  shihabLastMainUrlByTab: new Map(),
  mehediActiveRelayJobIds: new Set(),
  activeRelayJobOwnerTabById: new Map(),
  shihabWebRequestObservedUrlsByTab: new Map(),
  shihabActiveMediaFrameIdsByTab: new Map(),
  shihabCaptionCacheByTab: new Map(),
  shihabHandledDownloadIds: new Set(),
  mehediInterceptingDownloadIds: new Set(),
  shihabInFlightYtResolves: new Map(),
  shihabWorkerBootMs: Date.now(),
  mehediBrowserStartupUntilMs: 0,
  mehediHasTrustedClickInSession: false,
  mehediLastTrustedGestureGlobalMs: 0,
  mehediTrustedGestureUntilByTab: new Map(),
  mehediTrustedGestureByHost: new Map(),
  mehediTrustedClickedUrls: new Map(),
  mehediUserCreatedNewTabs: new Map(),
  mehediRequestSourceTabByUrl: new Map(),
  shihabPostBodyByUrl: new Map(),
  shihabLocalExcludedSites: new Set(),
  shihabIncognitoTabIds: new Set(),
  shihabContextMenuItemsCsv: "",
  shihabPairedServers: [],
  shihabActiveServerId: "local",
  shihabBridgeAuthToken: "",
  shihabBridgeTokenPromise: null,
  shihabBridgeAuthFailed: false,
  mehediRelayHotUntilMs: 0,
  shihabLastAppliedDnrEnabled: null,
  shihabLastAppliedExtSpec: "",
  shihabLastStoredShowVideoPanel: null,
  shihabLastGlobalBadgeKey: "",
  shihabUpdateStateHydrated: false,
  shihabUpdateState: {
    latestVersion: "",
    latestHtmlUrl: "",
    checkedAtMs: 0,
    dismissedVersion: ""
  },
  shihabLastNotifiedTabUpdateVer: ""
};

function shihabIsAlwaysBlockedSsrfIpv4Octets(a, b, c, d) {
  if (!Number.isInteger(a) || !Number.isInteger(b) || !Number.isInteger(c) || !Number.isInteger(d)) {
    return true;
  }
  if (a < 0 || a > 255 || b < 0 || b > 255 || c < 0 || c > 255 || d < 0 || d > 255) {
    return true;
  }
  return (
    a === 0 ||
    a === 127 ||
    (a === 169 && b === 254) ||
    (a === 100 && b === 100 && c === 100 && d === 200) ||
    (a === 192 && b === 0 && (c === 0 || c === 2)) ||
    (a === 198 && (b === 18 || b === 19)) ||
    (a === 198 && b === 51 && c === 100) ||
    (a === 203 && b === 0 && c === 113) ||
    a >= 224
  );
}

function shihabIsRoutablePrivateLanIpv4Octets(a, b, c, d) {
  if (shihabIsAlwaysBlockedSsrfIpv4Octets(a, b, c, d)) {
    return false;
  }
  return (
    a === 10 ||
    (a === 172 && b >= 16 && b <= 31) ||
    (a === 192 && b === 168) ||
    (a === 100 && b >= 64 && b <= 127)
  );
}

function shihabIsPrivateOrLocalIpv4Octets(a, b, c, d) {
  return shihabIsAlwaysBlockedSsrfIpv4Octets(a, b, c, d) || shihabIsRoutablePrivateLanIpv4Octets(a, b, c, d);
}

function shihabParseIpv4Part(shihabPart) {
  if (!shihabPart) return NaN;
  if (/^0x[0-9a-f]+$/i.test(shihabPart)) return parseInt(shihabPart.slice(2), 16);
  if (/^0[0-7]+$/.test(shihabPart)) return parseInt(shihabPart, 8);
  if (/^\d+$/.test(shihabPart)) return parseInt(shihabPart, 10);
  return NaN;
}

function shihabParseLooseIpv4Octets(shihabHost) {
  if (!shihabHost || shihabHost.includes(":")) return null;
  const shihabParts = shihabHost.split(".");
  if (shihabParts.length < 1 || shihabParts.length > 4) return null;
  const shihabVals = [];
  for (let i = 0; i < shihabParts.length; i++) {
    const v = shihabParseIpv4Part(shihabParts[i]);
    if (!Number.isFinite(v) || v < 0) return null;
    shihabVals.push(v);
  }
  let shihabNum = 0;
  if (shihabVals.length === 1) {
    if (shihabVals[0] > 0xffffffff) return null;
    shihabNum = shihabVals[0];
  } else if (shihabVals.length === 2) {
    if (shihabVals[0] > 0xff || shihabVals[1] > 0xffffff) return null;
    shihabNum = (shihabVals[0] * 16777216) + shihabVals[1];
  } else if (shihabVals.length === 3) {
    if (shihabVals[0] > 0xff || shihabVals[1] > 0xff || shihabVals[2] > 0xffff) return null;
    shihabNum = (shihabVals[0] * 16777216) + (shihabVals[1] * 65536) + shihabVals[2];
  } else {
    if (shihabVals[0] > 0xff || shihabVals[1] > 0xff || shihabVals[2] > 0xff || shihabVals[3] > 0xff) return null;
    return shihabVals;
  }
  return [
    (shihabNum >>> 24) & 0xff,
    (shihabNum >>> 16) & 0xff,
    (shihabNum >>> 8) & 0xff,
    shihabNum & 0xff
  ];
}

function shihabParseIpv6Groups(shihabRawV6) {
  if (!shihabRawV6 || typeof shihabRawV6 !== "string") return null;
  let shihabWork = shihabRawV6.toLowerCase();
  const shihabDottedTail = shihabWork.match(/:(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/);
  if (shihabDottedTail) {
    const o0 = parseInt(shihabDottedTail[1], 10);
    const o1 = parseInt(shihabDottedTail[2], 10);
    const o2 = parseInt(shihabDottedTail[3], 10);
    const o3 = parseInt(shihabDottedTail[4], 10);
    if (o0 > 255 || o1 > 255 || o2 > 255 || o3 > 255) return null;
    const hiHex = ((o0 << 8) | o1).toString(16);
    const loHex = ((o2 << 8) | o3).toString(16);
    shihabWork = shihabWork.slice(0, shihabWork.length - shihabDottedTail[0].length) + `:${hiHex}:${loHex}`;
  }
  const shihabDoubleSplit = shihabWork.split("::");
  if (shihabDoubleSplit.length > 2) return null;
  const parseSide = (sideStr) => {
    if (!sideStr) return [];
    const tokens = sideStr.split(":");
    const out = [];
    for (let i = 0; i < tokens.length; i++) {
      const tok = tokens[i];
      if (!/^[0-9a-f]{1,4}$/.test(tok)) return null;
      out.push(parseInt(tok, 16));
    }
    return out;
  };
  const left = parseSide(shihabDoubleSplit[0]);
  if (!left) return null;
  if (shihabDoubleSplit.length === 1) {
    return left.length === 8 ? left : null;
  }
  const right = parseSide(shihabDoubleSplit[1]);
  if (!right) return null;
  const missing = 8 - (left.length + right.length);
  if (missing < 1) return null;
  const groups = left.slice();
  for (let i = 0; i < missing; i++) groups.push(0);
  for (let i = 0; i < right.length; i++) groups.push(right[i]);
  return groups.length === 8 ? groups : null;
}

function shihabParseNormalizedHttpHost(mehediRawUrl) {
  if (!mehediRawUrl || typeof mehediRawUrl !== "string") return null;
  let shihabU = null;
  try {
    shihabU = new URL(mehediRawUrl);
  } catch (_) {
    return null;
  }
  if (shihabU.protocol !== "http:" && shihabU.protocol !== "https:") {
    return null;
  }
  let shihabHost = String(shihabU.hostname || "").toLowerCase().replace(/\.+$/, "");
  if (shihabHost.startsWith("[") && shihabHost.endsWith("]")) {
    shihabHost = shihabHost.slice(1, -1);
  }
  if (!shihabHost) return null;
  return shihabHost;
}

function shihabIsAlwaysBlockedSsrfUrl(mehediRawUrl) {
  const shihabHost = shihabParseNormalizedHttpHost(mehediRawUrl);
  if (!shihabHost) return true;

  if (
    shihabHost === "localhost" ||
    shihabHost.endsWith(".localhost") ||
    shihabHost.endsWith(".internal") ||
    shihabHost === "metadata.google.internal" ||
    shihabHost === "metadata.goog"
  ) {
    return true;
  }

  // IPv4 literal (including dotted quad and loose decimal/octal/hex forms)
  const mehediIpv4Octets = shihabParseLooseIpv4Octets(shihabHost);
  if (mehediIpv4Octets) {
    return shihabIsAlwaysBlockedSsrfIpv4Octets(
      mehediIpv4Octets[0],
      mehediIpv4Octets[1],
      mehediIpv4Octets[2],
      mehediIpv4Octets[3]
    );
  }

  // IPv6 literal
  if (shihabHost.includes(":")) {
    if (shihabHost.includes("%")) return true; // Scoped IPv6 link-local is always blocked
    const shihabGroups = shihabParseIpv6Groups(shihabHost);
    if (!shihabGroups) return true; // Fail closed on malformed IPv6
    const [g0, g1, g2, g3, g4, g5, g6, g7] = shihabGroups;
    const isAllZeroPrefix6 = g0 === 0 && g1 === 0 && g2 === 0 && g3 === 0 && g4 === 0 && g5 === 0;
    if (isAllZeroPrefix6 && g6 === 0 && (g7 === 0 || g7 === 1)) return true; // :: and ::1
    if ((g0 & 0xffc0) === 0xfe80) return true; // fe80::/10 Link-Local
    if ((g0 & 0xffc0) === 0xfec0) return true; // fec0::/10 Site-Local
    if ((g0 & 0xff00) === 0xff00) return true; // ff00::/8 Multicast
    if (g0 === 0xfd00 && g1 === 0x0ec2) return true; // AWS IPv6 IMDS fd00:ec2::/32
    if (g0 === 0x0064 && g1 === 0xff9b && g2 === 0 && g3 === 0 && g4 === 0 && g5 === 0) return true; // NAT64 64:ff9b::/96
    if (g0 === 0x0064 && g1 === 0xff9b && g2 === 0x0001) return true; // Local NAT64 64:ff9b:1::/48
    if (g0 === 0x2001 && g1 === 0x0000) return true; // Teredo 2001::/32
    if (g0 === 0x2002) {
      // 6to4 2002::/16 embedding IPv4
      return shihabIsAlwaysBlockedSsrfIpv4Octets((g1 >>> 8) & 0xff, g1 & 0xff, (g2 >>> 8) & 0xff, g2 & 0xff);
    }
    const isIpv4Mapped = g0 === 0 && g1 === 0 && g2 === 0 && g3 === 0 && g4 === 0 && g5 === 0xffff;
    const isIpv4Translated = g0 === 0 && g1 === 0 && g2 === 0 && g3 === 0 && g4 === 0xffff && g5 === 0;
    if (isIpv4Mapped || isIpv4Translated || isAllZeroPrefix6) {
      return shihabIsAlwaysBlockedSsrfIpv4Octets((g6 >>> 8) & 0xff, g6 & 0xff, (g7 >>> 8) & 0xff, g7 & 0xff);
    }
  }

  return false;
}

function shihabIsRoutablePrivateLanUrl(mehediRawUrl) {
  if (shihabIsAlwaysBlockedSsrfUrl(mehediRawUrl)) return false;
  const shihabHost = shihabParseNormalizedHttpHost(mehediRawUrl);
  if (!shihabHost) return false;

  if (shihabHost.endsWith(".local")) {
    return true;
  }

  const mehediIpv4Octets = shihabParseLooseIpv4Octets(shihabHost);
  if (mehediIpv4Octets) {
    return shihabIsRoutablePrivateLanIpv4Octets(
      mehediIpv4Octets[0],
      mehediIpv4Octets[1],
      mehediIpv4Octets[2],
      mehediIpv4Octets[3]
    );
  }

  if (shihabHost.includes(":")) {
    const shihabGroups = shihabParseIpv6Groups(shihabHost);
    if (!shihabGroups) return false;
    const [g0, g1, g2, g3, g4, g5, g6, g7] = shihabGroups;
    if ((g0 & 0xfe00) === 0xfc00) return true; // fc00::/7 Unique Local (fd00:ec2::/32 already blocked above)
    if (g0 === 0x2002) {
      return shihabIsRoutablePrivateLanIpv4Octets((g1 >>> 8) & 0xff, g1 & 0xff, (g2 >>> 8) & 0xff, g2 & 0xff);
    }
    const isAllZeroPrefix6 = g0 === 0 && g1 === 0 && g2 === 0 && g3 === 0 && g4 === 0 && g5 === 0;
    const isIpv4Mapped = g0 === 0 && g1 === 0 && g2 === 0 && g3 === 0 && g4 === 0 && g5 === 0xffff;
    const isIpv4Translated = g0 === 0 && g1 === 0 && g2 === 0 && g3 === 0 && g4 === 0xffff && g5 === 0;
    if (isIpv4Mapped || isIpv4Translated || isAllZeroPrefix6) {
      return shihabIsRoutablePrivateLanIpv4Octets((g6 >>> 8) & 0xff, g6 & 0xff, (g7 >>> 8) & 0xff, g7 & 0xff);
    }
  }

  return false;
}

function shihabIsDisallowedPrivateOrLocalUrl(mehediRawUrl, shihabAllowRoutablePrivateLan = false) {
  if (shihabIsAlwaysBlockedSsrfUrl(mehediRawUrl)) {
    return true;
  }
  if (!shihabAllowRoutablePrivateLan && shihabIsRoutablePrivateLanUrl(mehediRawUrl)) {
    return true;
  }
  return false;
}

function shihabIsServiceWorkerVirtualDownloadUrl(mehediRawUrl) {
  if (!mehediRawUrl || typeof mehediRawUrl !== "string") return false;
  let shihabU = null;
  try {
    shihabU = new URL(mehediRawUrl.trim());
  } catch (_) {
    return false;
  }
  if (shihabU.protocol !== "http:" && shihabU.protocol !== "https:") {
    return false;
  }
  const shihabHost = String(shihabU.hostname || "").toLowerCase().replace(/\.+$/, "");
  const shihabPath = String(shihabU.pathname || "");

  // WeTransfer browser-local Service Worker streaming endpoint (never blocks direct presigned WeTransfer CDN URLs!)
  if (
    ((/(^|\.)wetransfer\.com$/i.test(shihabHost) || /^local-bartender[^/]*\.wetransfer\.net$/i.test(shihabHost)) &&
      /^\/download\/local-bartender(?:\/|$)/i.test(shihabPath))
  ) {
    return true;
  }

  // StreamSaver.js virtual SW streaming endpoints
  if (/\/streamsaver\//i.test(shihabPath)) {
    return true;
  }
  if (/\/mitm\.html$/i.test(shihabPath)) {
    for (const [shihabK, shihabV] of shihabU.searchParams.entries()) {
      const kLow = String(shihabK || "").toLowerCase();
      const vLow = String(shihabV || "").toLowerCase();
      if (
        kLow === "stream" ||
        kLow === "streamsaver" ||
        kLow === "version" ||
        kLow === "filename" ||
        kLow === "download" ||
        kLow === "id" ||
        kLow.includes("stream") ||
        vLow.includes("stream")
      ) {
        return true;
      }
    }
  }

  // Proton Drive SW streaming endpoints
  if ((shihabHost === "drive.proton.me" || shihabHost === "drive.protonmail.com") && /^\/sw\//i.test(shihabPath)) {
    return true;
  }

  return false;
}

function shihabNormalizeObservedNetworkUrl(mehediRawUrl) {
  if (!mehediRawUrl || typeof mehediRawUrl !== "string") return "";
  const shihabTrimmed = mehediRawUrl.trim();
  if (!/^https?:\/\//i.test(shihabTrimmed)) return "";
  const shihabHashIdx = shihabTrimmed.indexOf("#");
  return shihabHashIdx >= 0 ? shihabTrimmed.slice(0, shihabHashIdx) : shihabTrimmed;
}

function shihabRecordObservedNetworkResponseUrl(mehediRawUrl) {
  const shihabKey = shihabNormalizeObservedNetworkUrl(mehediRawUrl);
  if (!shihabKey) return;
  const shihabNow = Date.now();
  if (shihabObservedNetworkResponseUrls.has(shihabKey)) {
    shihabObservedNetworkResponseUrls.delete(shihabKey);
  }
  shihabObservedNetworkResponseUrls.set(shihabKey, shihabNow);
  if (shihabObservedNetworkResponseUrls.size > SHIHAB_OBSERVED_NETWORK_RESPONSE_MAX) {
    for (const [mehediOldUrl, shihabSeenAt] of shihabObservedNetworkResponseUrls.entries()) {
      if ((shihabNow - shihabSeenAt) > SHIHAB_OBSERVED_NETWORK_RESPONSE_TTL_MS) {
        shihabObservedNetworkResponseUrls.delete(mehediOldUrl);
      }
    }
    while (shihabObservedNetworkResponseUrls.size > SHIHAB_OBSERVED_NETWORK_RESPONSE_MAX) {
      shihabObservedNetworkResponseUrls.delete(shihabObservedNetworkResponseUrls.keys().next().value);
    }
  }
}

function shihabWasNetworkResponseUrlObserved(mehediRawUrl) {
  const shihabKey = shihabNormalizeObservedNetworkUrl(mehediRawUrl);
  if (!shihabKey) return false;
  const shihabSeenAt = shihabObservedNetworkResponseUrls.get(shihabKey);
  if (typeof shihabSeenAt !== "number") return false;
  if ((Date.now() - shihabSeenAt) > SHIHAB_OBSERVED_NETWORK_RESPONSE_TTL_MS) {
    shihabObservedNetworkResponseUrls.delete(shihabKey);
    return false;
  }
  return true;
}

function shihabIsLikelyUnobservedSwVirtualDownload(mehediDownloadItem, shihabFinalUrl) {
  if (!shihabFinalUrl || typeof shihabFinalUrl !== "string" || !/^https?:\/\//i.test(shihabFinalUrl)) {
    return false;
  }
  if (!shihabWebRequestHeadersListenerActive) {
    return false;
  }
  if ((Date.now() - SHIHAB_EXTENSION_BOOT_MS) <= 5000) {
    return false;
  }
  if (
    shihabWasNetworkResponseUrlObserved(shihabFinalUrl) ||
    (mehediDownloadItem && mehediDownloadItem.url && shihabWasNetworkResponseUrlObserved(mehediDownloadItem.url))
  ) {
    return false;
  }

  let shihabParsedFinal = null;
  try {
    shihabParsedFinal = new URL(shihabFinalUrl);
  } catch (_) {
    return false;
  }

  let shihabSameOriginReferrer = false;
  if (mehediDownloadItem && typeof mehediDownloadItem.referrer === "string" && mehediDownloadItem.referrer) {
    try {
      shihabSameOriginReferrer = new URL(mehediDownloadItem.referrer).origin === shihabParsedFinal.origin;
    } catch (_) {}
  }
  const shihabHasByExtensionId = Boolean(mehediDownloadItem && mehediDownloadItem.byExtensionId);
  if (!shihabSameOriginReferrer && !shihabHasByExtensionId) {
    return false;
  }

  const shihabPathExtMatch = String(shihabParsedFinal.pathname || "").match(/\.([a-z0-9]{2,6})$/i);
  const shihabPathExt = shihabPathExtMatch ? shihabPathExtMatch[1].toLowerCase() : "";
  const shihabLeafName = mehediDownloadItem && mehediDownloadItem.filename
    ? String(mehediDownloadItem.filename).split(/[\\/]/).pop()
    : "";
  const shihabFileExt = shihabExtractExtensionFromUrlOrName("", shihabLeafName);
  if (
    shihabPathExt &&
    SHIHAB_DIRECT_DOWNLOAD_FILE_EXTS.has(shihabPathExt) &&
    (!shihabFileExt || shihabPathExt === shihabFileExt)
  ) {
    return false;
  }

  return true;
}

function shihabIsYouTubePageUrl(mehediRawUrl) {
  if (!mehediRawUrl || typeof mehediRawUrl !== "string") return false;
  try {
    const shihabU = new URL(mehediRawUrl);
    if (shihabU.protocol !== "http:" && shihabU.protocol !== "https:") return false;
    const shihabHost = String(shihabU.hostname || "").toLowerCase().replace(/\.+$/, "");
    return (
      shihabHost === "youtube.com" ||
      shihabHost.endsWith(".youtube.com") ||
      shihabHost === "youtu.be" ||
      shihabHost.endsWith(".youtu.be") ||
      shihabHost === "youtube-nocookie.com" ||
      shihabHost.endsWith(".youtube-nocookie.com")
    );
  } catch (_) {
    return false;
  }
}

function shihabGetRegistrableSite(mehediHostRaw) {
  const shihabHost = String(mehediHostRaw || "").toLowerCase().replace(/^\[|\]$/g, "").replace(/\.+$/, "");
  if (!shihabHost || !shihabHost.includes(".") || /^\d+\.\d+\.\d+\.\d+$/.test(shihabHost) || shihabHost.includes(":")) {
    return shihabHost;
  }
  const shihabParts = shihabHost.split(".").filter(Boolean);
  if (shihabParts.length <= 2) return shihabParts.join(".");
  const mehediLastTwo = `${shihabParts[shihabParts.length - 2]}.${shihabParts[shihabParts.length - 1]}`;
  if (SHIHAB_TWO_LABEL_PUBLIC_SUFFIXES.has(mehediLastTwo) && shihabParts.length >= 3) {
    return `${shihabParts[shihabParts.length - 3]}.${mehediLastTwo}`;
  }
  return mehediLastTwo;
}

function shihabIsKnownVideoCdnHost(mehediHostname) {
  const shihabHost = String(mehediHostname || "").toLowerCase().replace(/\.+$/, "");
  if (!shihabHost) return false;
  for (let i = 0; i < SHIHAB_KNOWN_VIDEO_CDN_SUFFIXES.length; i++) {
    const suffix = SHIHAB_KNOWN_VIDEO_CDN_SUFFIXES[i];
    if (shihabHost === suffix || shihabHost.endsWith("." + suffix)) {
      return true;
    }
  }
  return false;
}

function shihabRecordObservedWebRequestUrl(shihabTabId, mehediRawUrl, shihabNormUrl) {
  if (typeof shihabTabId !== "number" || shihabTabId < 0 || !mehediRawUrl) return;
  let shihabSet = shihabRuntimeState.shihabWebRequestObservedUrlsByTab.get(shihabTabId);
  if (!shihabSet) {
    shihabSet = new Set();
    shihabRuntimeState.shihabWebRequestObservedUrlsByTab.set(shihabTabId, shihabSet);
  }
  shihabSet.add(mehediRawUrl);
  if (shihabNormUrl && shihabNormUrl !== mehediRawUrl) {
    shihabSet.add(shihabNormUrl);
  }
  while (shihabSet.size > SHIHAB_MAX_OBSERVED_URLS_PER_TAB) {
    shihabSet.delete(shihabSet.values().next().value);
  }
}

function shihabIsUrlObservedInTab(shihabTabId, mehediRawUrl, shihabNormUrl) {
  if (typeof shihabTabId !== "number" || shihabTabId < 0) return false;
  const shihabSet = shihabRuntimeState.shihabWebRequestObservedUrlsByTab.get(shihabTabId);
  if (!shihabSet) return false;
  if (mehediRawUrl && shihabSet.has(mehediRawUrl)) return true;
  if (shihabNormUrl && shihabSet.has(shihabNormUrl)) return true;
  return false;
}

function shihabUrlsShareRegistrableSite(shihabUrlA, mehediUrlB) {
  if (!shihabUrlA || !mehediUrlB) return false;
  try {
    const shihabHostA = new URL(shihabUrlA).hostname;
    const mehediHostB = new URL(mehediUrlB).hostname;
    const shihabSiteA = shihabGetRegistrableSite(shihabHostA);
    const mehediSiteB = shihabGetRegistrableSite(mehediHostB);
    return Boolean(shihabSiteA && mehediSiteB && shihabSiteA === mehediSiteB);
  } catch (_) {
    return false;
  }
}

async function shihabResolveAuthoritativeTabUrl(shihabTabId) {
  if (typeof shihabTabId !== "number" || shihabTabId < 0) return "";
  try {
    const shihabTab = await chrome.tabs.get(shihabTabId);
    if (shihabTab && typeof shihabTab.url === "string" && /^https?:\/\//i.test(shihabTab.url)) {
      return shihabTab.url;
    }
  } catch (_) {}
  return shihabRuntimeState.shihabLastMainUrlByTab.get(shihabTabId) || "";
}

function shihabCanIncludeCredentialsForBgFetch(mehediTargetUrl, shihabTabId, shihabOmitFlag, shihabAuthoritativeTabUrl) {
  if (shihabOmitFlag) return false;
  if (!mehediTargetUrl || typeof shihabTabId !== "number" || shihabTabId < 0) return false;

  // Bind credential eligibility strictly to the authoritative tab URL — never trust postMessage referers.
  const shihabTabUrl =
    (typeof shihabAuthoritativeTabUrl === "string" && /^https?:\/\//i.test(shihabAuthoritativeTabUrl)
      ? shihabAuthoritativeTabUrl
      : "") ||
    shihabRuntimeState.shihabLastMainUrlByTab.get(shihabTabId) ||
    "";
  if (!shihabTabUrl) return false;

  const shihabAllowRoutablePrivateLan = shihabIsRoutablePrivateLanUrl(shihabTabUrl);
  if (shihabIsDisallowedPrivateOrLocalUrl(mehediTargetUrl, shihabAllowRoutablePrivateLan)) return false;

  try {
    const shihabTargetParsed = new URL(mehediTargetUrl);
    const shihabTabParsed = new URL(shihabTabUrl);
    if (shihabTargetParsed.protocol !== "http:" && shihabTargetParsed.protocol !== "https:") return false;
    if (shihabTabParsed.protocol !== "http:" && shihabTabParsed.protocol !== "https:") return false;
    // Never downgrade HTTPS tab credentials to plain HTTP.
    if (shihabTabParsed.protocol === "https:" && shihabTargetParsed.protocol !== "https:") return false;
    if (shihabTargetParsed.origin === shihabTabParsed.origin) {
      return true;
    }
    if (
      shihabTargetParsed.protocol === "https:" &&
      shihabTabParsed.protocol === "https:" &&
      shihabUrlsShareRegistrableSite(mehediTargetUrl, shihabTabUrl)
    ) {
      return true;
    }
  } catch (_) {}
  return false;
}

async function shihabSafeBgFetch(mehediStartUrl, shihabOptions, mehediMaxRedirects = 5) {
  const shihabLimit = Math.max(0, Math.min(10, Number.isFinite(Number(mehediMaxRedirects)) ? Number(mehediMaxRedirects) : 5));
  let shihabCurrentUrl = String(mehediStartUrl || "").trim();
  const shihabAllowRoutablePrivateLan = Boolean(shihabOptions && shihabOptions.allowRoutablePrivateLan);
  const shihabBaseOpts = Object.assign({}, shihabOptions || {});
  delete shihabBaseOpts.allowRoutablePrivateLan;
  let shihabMethod = String(shihabBaseOpts.method || "GET").toUpperCase();
  let shihabCreds = shihabBaseOpts.credentials || "omit";
  let shihabHeaders = shihabBaseOpts.headers ? Object.assign({}, shihabBaseOpts.headers) : undefined;
  let shihabBody = shihabBaseOpts.body;

  for (let shihabHop = 0; shihabHop <= shihabLimit; shihabHop++) {
    if (shihabIsDisallowedPrivateOrLocalUrl(shihabCurrentUrl, shihabAllowRoutablePrivateLan)) {
      throw new Error("Blocked disallowed private/local fetch target");
    }
    const shihabHopOpts = Object.assign({}, shihabBaseOpts, {
      method: shihabMethod,
      credentials: shihabCreds,
      redirect: "manual"
    });
    if (shihabHeaders) {
      shihabHopOpts.headers = shihabHeaders;
    } else {
      delete shihabHopOpts.headers;
    }
    if (shihabBody !== undefined) {
      shihabHopOpts.body = shihabBody;
    } else {
      delete shihabHopOpts.body;
    }

    const shihabResp = await fetch(shihabCurrentUrl, shihabHopOpts);
    if (shihabResp.type === "opaqueredirect") {
      throw new Error("Blocked uninspectable opaque redirect");
    }
    const shihabIsRedirect =
      shihabResp.status === 301 ||
      shihabResp.status === 302 ||
      shihabResp.status === 303 ||
      shihabResp.status === 307 ||
      shihabResp.status === 308;
    if (!shihabIsRedirect) {
      return shihabResp;
    }
    if (shihabHop >= shihabLimit) {
      throw new Error("Too many redirects");
    }
    const shihabLoc = shihabResp.headers ? shihabResp.headers.get("location") : "";
    if (!shihabLoc) {
      throw new Error("Redirect missing Location header");
    }
    let shihabPrevParsed = null;
    let shihabNextParsed = null;
    try {
      shihabPrevParsed = new URL(shihabCurrentUrl);
      shihabNextParsed = new URL(shihabLoc, shihabCurrentUrl);
    } catch (_) {
      throw new Error("Blocked malformed redirect URL");
    }
    const shihabNextUrl = shihabNextParsed.toString();
    if (shihabIsDisallowedPrivateOrLocalUrl(shihabNextUrl, shihabAllowRoutablePrivateLan)) {
      throw new Error("Blocked redirect to disallowed private/local address");
    }
    const shihabCrossOrigin = shihabPrevParsed.origin !== shihabNextParsed.origin;
    const shihabDowngrade = shihabPrevParsed.protocol === "https:" && shihabNextParsed.protocol !== "https:";
    if (shihabCrossOrigin || shihabDowngrade) {
      shihabCreds = "omit";
      if (shihabHeaders) {
        const shihabCleaned = {};
        for (const [k, v] of Object.entries(shihabHeaders)) {
          const kl = k.toLowerCase();
          if (kl === "authorization" || kl === "cookie") continue;
          shihabCleaned[k] = v;
        }
        shihabHeaders = shihabCleaned;
      }
    }
    if (shihabResp.status === 303 || ((shihabResp.status === 301 || shihabResp.status === 302) && shihabMethod === "POST")) {
      shihabMethod = "GET";
      shihabBody = undefined;
    }
    shihabCurrentUrl = shihabNextUrl;
  }
  throw new Error("Too many redirects");
}

function shihabTrackActiveMediaFrame(shihabTabId, mehediFrameId) {
  if (typeof shihabTabId !== "number" || shihabTabId < 0) return;
  const shihabFid = typeof mehediFrameId === "number" && mehediFrameId >= 0 ? mehediFrameId : 0;
  let shihabFrameSet = shihabRuntimeState.shihabActiveMediaFrameIdsByTab.get(shihabTabId);
  if (!shihabFrameSet) {
    shihabFrameSet = new Set();
    shihabRuntimeState.shihabActiveMediaFrameIdsByTab.set(shihabTabId, shihabFrameSet);
  }
  shihabFrameSet.add(shihabFid);
  while (shihabFrameSet.size > 32) {
    shihabFrameSet.delete(shihabFrameSet.values().next().value);
  }
}

function shihabCompileWildcardPatterns(mehediPatternsList) {
  const shihabOut = [];
  if (!Array.isArray(mehediPatternsList)) return shihabOut;
  for (let i = 0; i < mehediPatternsList.length; i++) {
    const shihabPat = String(mehediPatternsList[i] || "").trim();
    if (!shihabPat) continue;
    const mehediEsc = shihabPat.replace(/[.+^${}()|[\]\\]/g, "\\$&").replace(/\*/g, ".*").replace(/\?/g, ".");
    try {
      shihabOut.push(new RegExp("^" + mehediEsc + "$", "i"));
    } catch (_) {}
  }
  return shihabOut;
}

function shihabRefreshCompiledExclusionRegexes() {
  const shihabHostKey = shihabRuntimeState.shihabExcludedPatterns.join("\n");
  if (shihabHostKey !== shihabRuntimeState.shihabLastCompiledHostPatternsKey) {
    shihabRuntimeState.shihabLastCompiledHostPatternsKey = shihabHostKey;
    shihabRuntimeState.shihabCompiledExcludedHostRegexes = shihabCompileWildcardPatterns(shihabRuntimeState.shihabExcludedPatterns);
  }
  const mehediAddrKey = shihabRuntimeState.mehediExcludedAddressPatterns.join("\n");
  if (mehediAddrKey !== shihabRuntimeState.shihabLastCompiledAddressPatternsKey) {
    shihabRuntimeState.shihabLastCompiledAddressPatternsKey = mehediAddrKey;
    shihabRuntimeState.mehediCompiledExcludedAddressRegexes = shihabCompileWildcardPatterns(shihabRuntimeState.mehediExcludedAddressPatterns);
  }
}
shihabRefreshCompiledExclusionRegexes();

function shihabIsPoisonedYouTubeWebParsedUrl(shihabU) {
  if (!shihabU) return false;
  const mehediH = (shihabU.hostname || "").toLowerCase();
  if (!mehediH.endsWith(".googlevideo.com") && mehediH !== "googlevideo.com") return false;
  const shihabClient = (shihabU.searchParams.get("c") || "").toUpperCase();
  if (
    shihabClient === "WEB" ||
    shihabClient === "MWEB" ||
    shihabClient === "WEB_REMIX" ||
    shihabClient === "WEB_CREATOR" ||
    shihabClient === "TVHTML5"
  ) {
    return true;
  }
  if (shihabU.searchParams.has("siu") || shihabU.searchParams.has("sabr") || shihabU.searchParams.has("ump")) {
    return true;
  }
  return false;
}

function shihabIsPoisonedYouTubeWebUrl(mehediRawUrl) {
  if (!mehediRawUrl || typeof mehediRawUrl !== "string") return false;
  if (!mehediRawUrl.includes("googlevideo.com")) return false;
  try {
    return shihabIsPoisonedYouTubeWebParsedUrl(new URL(mehediRawUrl));
  } catch (_) {}
  return false;
}

function mehediExtractYouTubeVideoIdFromPageUrl(shihabPageUrl) {
  if (!shihabPageUrl || typeof shihabPageUrl !== "string") return "";
  try {
    const mehediU = new URL(shihabPageUrl);
    const shihabH = (mehediU.hostname || "").toLowerCase();
    if (shihabH === "youtu.be" || shihabH.endsWith(".youtu.be")) {
      const mehediSeg = (mehediU.pathname || "").replace(/^\/+/, "").split("/")[0] || "";
      return /^[A-Za-z0-9_-]{11}$/.test(mehediSeg) ? mehediSeg : "";
    }
    if (
      shihabH === "youtube.com" ||
      shihabH.endsWith(".youtube.com") ||
      shihabH === "youtube-nocookie.com" ||
      shihabH.endsWith(".youtube-nocookie.com")
    ) {
      const mehediV = mehediU.searchParams.get("v") || "";
      if (/^[A-Za-z0-9_-]{11}$/.test(mehediV)) return mehediV;
      const shihabM = (mehediU.pathname || "").match(/^\/(?:shorts|embed|live|v)\/([A-Za-z0-9_-]{11})(?:[/?#]|$)/i);
      if (shihabM && shihabM[1]) return shihabM[1];
    }
  } catch (_) {}
  return "";
}

function shihabApplyExtensionSpec(mehediRawString) {
  const shihabNormInput = String(mehediRawString || SHIHAB_DEFAULT_EXTENSIONS);
  if (shihabNormInput === shihabRuntimeState.shihabLastAppliedExtSpec) {
    return;
  }
  shihabRuntimeState.shihabLastAppliedExtSpec = shihabNormInput;
  const shihabExactSet = new Set();
  const mehediWildcards = [];
  const shihabParts = shihabNormInput.toLowerCase().split(/[\s,;]+/);
  for (const mehediTok of shihabParts) {
    const shihabClean = mehediTok.replace(/^\.+/, "").trim();
    if (!shihabClean) continue;
    if (shihabClean.includes("*") || shihabClean.includes("?")) {
      const mehediEsc = shihabClean.replace(/[.+^${}()|[\]\\]/g, "\\$&").replace(/\*/g, ".*").replace(/\?/g, ".");
      mehediWildcards.push(new RegExp("^" + mehediEsc + "$", "i"));
    } else {
      shihabExactSet.add(shihabClean);
    }
  }
  shihabRuntimeState.mehediCaptureExtensionsSet = shihabExactSet;
  shihabRuntimeState.shihabCaptureWildcardRegexes = mehediWildcards;
}
shihabApplyExtensionSpec(SHIHAB_DEFAULT_EXTENSIONS);

function mehediMatchesConfiguredExtension(shihabExtCandidate) {
  if (!shihabExtCandidate) return false;
  const mehediClean = String(shihabExtCandidate).toLowerCase().replace(/^\.+/, "").trim();
  if (!mehediClean) return false;
  if (shihabRuntimeState.mehediCaptureExtensionsSet.has(mehediClean)) {
    return true;
  }
  for (const shihabRx of shihabRuntimeState.shihabCaptureWildcardRegexes) {
    if (shihabRx.test(mehediClean)) {
      return true;
    }
  }
  return false;
}

function shihabExtractContentDispositionFileName(mehediRawDisp) {
  if (!mehediRawDisp) return "";
  const shihabStarMatch = String(mehediRawDisp).match(/filename\*\s*=\s*(?:UTF-8''|utf-8'')?([^;\r\n]+)/i);
  if (shihabStarMatch && shihabStarMatch[1]) {
    try {
      const mehediDecoded = decodeURIComponent(shihabStarMatch[1].trim().replace(/^["']|["']$/g, ""));
      if (mehediDecoded) return mehediDecoded;
    } catch (_) {}
  }
  const mehediQuotedMatch = String(mehediRawDisp).match(/filename\s*=\s*"([^"]+)"/i);
  if (mehediQuotedMatch && mehediQuotedMatch[1]) {
    return mehediQuotedMatch[1].trim();
  }
  const shihabPlainMatch = String(mehediRawDisp).match(/filename\s*=\s*([^;\r\n]+)/i);
  if (shihabPlainMatch && shihabPlainMatch[1]) {
    return shihabPlainMatch[1].trim().replace(/^["']|["']$/g, "");
  }
  return "";
}

function mehediInferExtensionFromAttachmentMime(shihabMimeRaw, mehediHasAttachmentHeader) {
  const shihabMime = String(shihabMimeRaw || "").split(";")[0].trim().toLowerCase();
  if (!shihabMime) return "";
  if (MEHEDI_MIME_EXT_TABLE[shihabMime]) {
    return MEHEDI_MIME_EXT_TABLE[shihabMime];
  }
  if (mehediHasAttachmentHeader && shihabMime === "application/pdf") {
    return "pdf";
  }
  return "";
}

function mehediWildcardMatchHost(shihabHostname, mehediPatternsList) {
  if (!shihabHostname) return false;
  const shihabLowerHost = shihabHostname.toLowerCase();
  if (mehediPatternsList === shihabRuntimeState.shihabExcludedPatterns) {
    shihabRefreshCompiledExclusionRegexes();
    const shihabPre = shihabRuntimeState.shihabCompiledExcludedHostRegexes;
    for (let i = 0; i < shihabPre.length; i++) {
      if (shihabPre[i].test(shihabLowerHost)) return true;
    }
    return false;
  }
  if (!Array.isArray(mehediPatternsList)) {
    return false;
  }
  const shihabCompiled = shihabCompileWildcardPatterns(mehediPatternsList);
  for (let i = 0; i < shihabCompiled.length; i++) {
    if (shihabCompiled[i].test(shihabLowerHost)) {
      return true;
    }
  }
  return false;
}

function shihabHeightRatingFromDimensions(mehediWidth, shihabHeight) {
  const mehediW = Number(mehediWidth || 0);
  const shihabH = Number(shihabHeight || 0);
  if (mehediW <= 0 && shihabH <= 0) return "";
  const mehediShortEdge = (mehediW > 0 && shihabH > 0) ? Math.min(mehediW, shihabH) : Math.max(mehediW, shihabH);
  if (mehediShortEdge >= 2000) return "2160p";
  if (mehediShortEdge >= 1350) return "1440p";
  if (mehediShortEdge >= 1000) return "1080p";
  if (mehediShortEdge >= 680) return "720p";
  if (mehediShortEdge >= 510) return "540p";
  if (mehediShortEdge >= 440) return "480p";
  if (mehediShortEdge >= 320) return "360p";
  if (mehediShortEdge >= 210) return "240p";
  return "144p";
}

function mehediNumericHeightRank(shihabResLabel) {
  const mehediMatch = String(shihabResLabel || "").match(/(\d{3,4})p/i);
  return mehediMatch ? parseInt(mehediMatch[1], 10) : 0;
}

function shihabExtractQueryDispositionFileName(mehediRawUrl) {
  if (!mehediRawUrl) return "";
  try {
    const shihabParsed = new URL(mehediRawUrl);
    const shihabQueryDisp = shihabParsed.searchParams.get("response-content-disposition") || "";
    if (shihabQueryDisp) {
      return shihabExtractContentDispositionFileName(shihabQueryDisp);
    }
  } catch (_) {}
  return "";
}

function shihabExtractExtensionFromParsedUrl(shihabParsed, shihabFilename) {
  if (shihabFilename) {
    const mehediDot = shihabFilename.lastIndexOf(".");
    if (mehediDot > 0 && mehediDot < shihabFilename.length - 1) {
      return shihabFilename.slice(mehediDot + 1).toLowerCase();
    }
  }
  if (!shihabParsed) return "";
  try {
    const mehediItag = parseInt(shihabParsed.searchParams.get("itag") || "0", 10);
    if (mehediItag && SHIHAB_YOUTUBE_ITAG_MAP[mehediItag]) {
      return SHIHAB_YOUTUBE_ITAG_MAP[mehediItag].mehediExt;
    }
    const mehediQueryMime = (shihabParsed.searchParams.get("mime") || "").toLowerCase();
    if (mehediQueryMime.includes("mp4")) return mehediQueryMime.startsWith("audio/") ? "m4a" : "mp4";
    if (mehediQueryMime.includes("webm")) return "webm";
    if (mehediQueryMime.includes("mpegurl")) return "m3u8";

    const mehediLeaf = decodeURIComponent(shihabParsed.pathname.split("/").pop() || "");
    const shihabDot = mehediLeaf.lastIndexOf(".");
    if (shihabDot > 0 && shihabDot < mehediLeaf.length - 1) {
      return mehediLeaf.slice(shihabDot + 1).toLowerCase();
    }

    // Presigned object-storage links (e.g. Cloudflare R2 / AWS S3 / B2) often carry extension in response-content-disposition
    const shihabQueryDisp = shihabParsed.searchParams.get("response-content-disposition") || "";
    const mehediDispName = shihabQueryDisp ? shihabExtractContentDispositionFileName(shihabQueryDisp) : "";
    if (mehediDispName) {
      const mehediDispDot = mehediDispName.lastIndexOf(".");
      if (mehediDispDot > 0 && mehediDispDot < mehediDispName.length - 1) {
        return mehediDispName.slice(mehediDispDot + 1).toLowerCase();
      }
    }
    const shihabQueryRespType = shihabParsed.searchParams.get("response-content-type") || "";
    if (shihabQueryRespType) {
      const mehediRespExt = mehediInferExtensionFromAttachmentMime(shihabQueryRespType, Boolean(mehediDispName));
      if (mehediRespExt) return mehediRespExt;
    }
  } catch (shihabErr) {
    // Ignore malformed URL
  }
  return "";
}

function shihabExtractExtensionFromUrlOrName(mehediUrl, shihabFilename) {
  if (shihabFilename) {
    const mehediDot = shihabFilename.lastIndexOf(".");
    if (mehediDot > 0 && mehediDot < shihabFilename.length - 1) {
      return shihabFilename.slice(mehediDot + 1).toLowerCase();
    }
  }
  try {
    return shihabExtractExtensionFromParsedUrl(new URL(mehediUrl), "");
  } catch (_) {}
  return "";
}

function shihabIsGibberishOrCdnFileName(mehediRawName) {
  if (!mehediRawName) return true;
  const shihabBase = String(mehediRawName).split(/[\\/]/).pop().replace(/\.[a-z0-9]{2,5}$/i, "").trim();
  if (!shihabBase || shihabBase.length < 2) return true;

  if (SHIHAB_GENERIC_CDN_NAME_SET.has(shihabBase.toLowerCase())) return true;

  if (/^(AQ[A-Za-z0-9_-]{8,}|An[A-Za-z0-9_-]{8,}|[0-9]{6,}_[0-9]{6,}[0-9_a-z]*)$/i.test(shihabBase)) {
    return true;
  }
  if (!/\s/.test(shihabBase)) {
    if (/^[0-9a-f-]{16,}$/i.test(shihabBase)) return true;
    if (shihabBase.length >= 22 && /^[A-Za-z0-9_-]+$/.test(shihabBase)) {
      const mehediTransitions = (shihabBase.match(/[a-z][A-Z]|[A-Z][a-z][0-9]|[0-9][A-Za-z]/g) || []).length;
      if (mehediTransitions >= 3) return true;
    }
  }
  return false;
}

function mehediSanitizeVideoTitleForFile(shihabRawTitle, mehediFallbackUrl) {
  let shihabClean = String(shihabRawTitle || "")
    .replace(/^\(\d+\+?\)\s*/, "")
    .replace(/^[▶►•·\s]+/, "")
    .replace(/\s*(?:[|\-·•—]\s*(?:Facebook|Watch|Reels|YouTube|Instagram|TikTok|X|Twitter|Reddit|Vimeo|Dailymotion|Twitch))+\s*$/gi, "")
    .replace(/\s*(?:Hide translation|See translation|See original|Translated from [A-Za-z ]+)\s*$/gi, "")
    .replace(/\s*(?:\.\.\.|…)?\s*(?:more|See more|See less|আরও দেখুন|কম দেখুন)\s*$/gi, "")
    .replace(/[\\/:*?"<>|\x00-\x1f]+/g, " ")
    .replace(/\s+/g, " ")
    .replace(/[. ]+$/, "")
    .trim();

  const mehediNoiseOnly = /^(facebook|reels?|watch|youtube|instagram|home|notifications|video|untitled|mhs video|mhs_video)$/i;
  if (!shihabClean || mehediNoiseOnly.test(shihabClean)) {
    shihabClean = "";
  }

  if (!shihabClean && mehediFallbackUrl) {
    try {
      const shihabPage = new URL(mehediFallbackUrl);
      const mehediReelMatch = shihabPage.pathname.match(/\/(reel|reels|p|videos|shorts|watch)\/([A-Za-z0-9_-]+)/i);
      const shihabHostShort = shihabPage.hostname.replace(/^www\./i, "").split(".")[0];
      const mehediSiteLabel = shihabHostShort ? (shihabHostShort.charAt(0).toUpperCase() + shihabHostShort.slice(1)) : "Video";
      if (mehediReelMatch) {
        shihabClean = `${mehediSiteLabel} ${mehediReelMatch[1]} ${mehediReelMatch[2]}`;
      } else if (shihabPage.searchParams.get("v")) {
        shihabClean = `${mehediSiteLabel} Video ${shihabPage.searchParams.get("v")}`;
      } else {
        shihabClean = `${mehediSiteLabel} Video`;
      }
    } catch (mehediErr) {
      shihabClean = "Video";
    }
  }

  if (shihabClean.length > 105) {
    shihabClean = shihabClean.slice(0, 105).trim();
  }
  return shihabClean || "Video";
}

const SHIHAB_SESSION_STREAMS_KEY = "shihabTabStreamsSessionV2";
let shihabPersistStreamsTimer = null;
const shihabInvalidatedDuringHydrateTabIds = new Set();
let shihabHydrationCompleted = false;

function shihabSanitizeHttpHeaderUrl(mehediRaw) {
  if (!mehediRaw || typeof mehediRaw !== "string") return "";
  const shihabTrim = mehediRaw.trim();
  return /^https?:\/\//i.test(shihabTrim) ? shihabTrim : "";
}

function shihabIsHlsManifestEncrypted(mehediHlsText) {
  if (!mehediHlsText || typeof mehediHlsText !== "string") return false;
  const shihabLines = mehediHlsText.split(/\r?\n/);
  for (let mehediI = 0; mehediI < shihabLines.length; mehediI++) {
    const shihabLine = shihabLines[mehediI].trim();
    if (/^#EXT-X-(?:SESSION-)?KEY:/i.test(shihabLine)) {
      if (!/\bMETHOD=NONE\b/i.test(shihabLine)) {
        return true;
      }
    }
  }
  return false;
}

const SHIHAB_EPHEMERAL_HLS_QUERY_PARAMS = new Set([
  "token", "sig", "signature", "exp", "expires", "hdnts", "hdnea",
  "t", "ts", "timestamp", "auth", "key", "hash", "nonce", "_", "cb"
]);

function shihabCanonicalHlsGroupUrl(mehediRawUrl) {
  if (!mehediRawUrl || typeof mehediRawUrl !== "string") return "";
  try {
    const shihabU = new URL(mehediRawUrl);
    for (const mehediKey of Array.from(shihabU.searchParams.keys())) {
      if (SHIHAB_EPHEMERAL_HLS_QUERY_PARAMS.has(mehediKey.toLowerCase())) {
        shihabU.searchParams.delete(mehediKey);
      }
    }
    shihabU.hash = "";
    return shihabU.toString();
  } catch (_) {
    return mehediRawUrl.split("#")[0];
  }
}

function shihabGetExpandedHlsSetForTab(mehediTabId) {
  let shihabSet = shihabRuntimeState.shihabExpandedHlsUrlsByTab.get(mehediTabId);
  if (!shihabSet) {
    shihabSet = new Set();
    shihabRuntimeState.shihabExpandedHlsUrlsByTab.set(mehediTabId, shihabSet);
  }
  return shihabSet;
}

function shihabSchedulePersistTabStreams() {
  if (!chrome.storage || !chrome.storage.session) return;
  if (shihabPersistStreamsTimer) return;
  shihabPersistStreamsTimer = setTimeout(() => {
    shihabPersistStreamsTimer = null;
    try {
      const shihabStreamsSnap = {};
      const shihabUrlsSnap = {};
      // Keep persisted session snapshot safely below Chrome 109-111's 1 MB chrome.storage.session quota (~700 KB budget)
      const SHIHAB_MAX_SESSION_BYTES = 700 * 1024;
      let mehediEstBytes = 0;
      const mehediEntries = Array.from(shihabRuntimeState.mehediDetectedStreamsByTab.entries()).slice(-20);
      for (let i = mehediEntries.length - 1; i >= 0 && mehediEstBytes < SHIHAB_MAX_SESSION_BYTES; i--) {
        const [mehediTid, shihabList] = mehediEntries[i];
        if (shihabIsTabIncognito(mehediTid, undefined)) continue;
        if (!Array.isArray(shihabList) || shihabList.length === 0) continue;
        const mehediSlice = shihabList.slice(-140);
        const shihabKeptForTab = [];
        for (let j = mehediSlice.length - 1; j >= 0; j--) {
          const mehediRec = mehediSlice[j];
          if (!mehediRec) continue;
          const shihabRecEst = (mehediRec.shihabStreamUrl ? mehediRec.shihabStreamUrl.length : 0) + 450;
          if (mehediEstBytes + shihabRecEst > SHIHAB_MAX_SESSION_BYTES) break;
          mehediEstBytes += shihabRecEst;
          shihabKeptForTab.push(mehediRec);
        }
        if (shihabKeptForTab.length > 0) {
          shihabKeptForTab.reverse();
          shihabStreamsSnap[String(mehediTid)] = shihabKeptForTab;
        }
      }
      const mehediUrlEntries = Array.from(shihabRuntimeState.shihabLastMainUrlByTab.entries()).slice(-40);
      for (const [mehediTid, shihabUrl] of mehediUrlEntries) {
        if (shihabIsTabIncognito(mehediTid, undefined)) continue;
        if (shihabUrl) shihabUrlsSnap[String(mehediTid)] = shihabUrl;
      }
      chrome.storage.session.set({
        [SHIHAB_SESSION_STREAMS_KEY]: { streams: shihabStreamsSnap, urls: shihabUrlsSnap }
      }).catch(() => {});
    } catch (_) {}
  }, 320);
}

const shihabSessionHydratePromise = (async () => {
  try {
    if (!chrome.storage || !chrome.storage.session) return;
    const mehediStored = await chrome.storage.session.get([SHIHAB_SESSION_STREAMS_KEY]);
    const shihabWrap = mehediStored && mehediStored[SHIHAB_SESSION_STREAMS_KEY];
    if (!shihabWrap || typeof shihabWrap !== "object") return;
    const shihabSnap = shihabWrap.streams && typeof shihabWrap.streams === "object" ? shihabWrap.streams : {};
    const shihabUrls = shihabWrap.urls && typeof shihabWrap.urls === "object" ? shihabWrap.urls : {};
    for (const [mehediTidStr, shihabUrl] of Object.entries(shihabUrls)) {
      const shihabTid = parseInt(mehediTidStr, 10);
      if (Number.isFinite(shihabTid) && shihabTid >= 0 && !shihabInvalidatedDuringHydrateTabIds.has(shihabTid) && !shihabRuntimeState.shihabLastMainUrlByTab.has(shihabTid) && typeof shihabUrl === "string") {
        shihabRuntimeState.shihabLastMainUrlByTab.set(shihabTid, shihabUrl);
      }
    }
    for (const [mehediTidStr, shihabList] of Object.entries(shihabSnap)) {
      const shihabTid = parseInt(mehediTidStr, 10);
      if (!Number.isFinite(shihabTid) || shihabTid < 0 || shihabInvalidatedDuringHydrateTabIds.has(shihabTid) || !Array.isArray(shihabList) || shihabList.length === 0) continue;
      const mehediCurrent = shihabRuntimeState.mehediDetectedStreamsByTab.get(shihabTid);
      if (!mehediCurrent || mehediCurrent.length === 0) {
        shihabRuntimeState.mehediDetectedStreamsByTab.set(shihabTid, shihabList);
      } else {
        const shihabExistingUrls = new Set(mehediCurrent.map((r) => r && r.shihabStreamUrl));
        for (const mehediRec of shihabList) {
          if (mehediRec && mehediRec.shihabStreamUrl && !shihabExistingUrls.has(mehediRec.shihabStreamUrl)) {
            mehediCurrent.push(mehediRec);
            shihabExistingUrls.add(mehediRec.shihabStreamUrl);
          }
        }
      }
    }
  } catch (_) {
  } finally {
    shihabHydrationCompleted = true;
    shihabInvalidatedDuringHydrateTabIds.clear();
  }
})();

const SHIHAB_KNOWN_MEDIA_EXTENSIONS = new Set([
  "mp4", "mkv", "webm", "mov", "m4v", "flv", "avi", "3gp", "ogv",
  "m3u8", "m3u", "mp3", "m4a", "aac", "flac", "wav", "ogg", "opus"
]);

function shihabExtractKnownMediaExtensionFromParsedUrl(shihabParsed, shihabFilename) {
  const shihabRawExt = shihabExtractExtensionFromParsedUrl(shihabParsed, shihabFilename || "");
  return shihabRawExt && SHIHAB_KNOWN_MEDIA_EXTENSIONS.has(shihabRawExt) ? shihabRawExt : "";
}

function shihabExtractKnownMediaExtension(mehediUrl, shihabFilename) {
  const shihabRawExt = shihabExtractExtensionFromUrlOrName(mehediUrl, shihabFilename || "");
  return shihabRawExt && SHIHAB_KNOWN_MEDIA_EXTENSIONS.has(shihabRawExt) ? shihabRawExt : "";
}

const SHIHAB_BG_SLICE_STRIP_PARAMS = new Set(["bytestart", "byteend", "alr"]);
const SHIHAB_BG_EFG_RX_XPV = /"xpv_asset_id"\s*:\s*(?:"(\d{5,})"|(\d{5,}))/;
const SHIHAB_BG_EFG_RX_XPV_OVR = /"xpv_asset_override_id"\s*:\s*(?:"(\d{5,})"|(\d{5,}))/;
const SHIHAB_BG_EFG_RX_VID = /"video_id"\s*:\s*(?:"(\d{5,})"|(\d{5,}))/;
const SHIHAB_BG_EFG_RX_MEDIA = /"media_id"\s*:\s*(?:"(\d{5,})"|(\d{5,}))/;
const SHIHAB_BG_EFG_RX_AST = /"asset_id"\s*:\s*(?:"(\d{5,})"|(\d{5,}))/;
const SHIHAB_BG_EFG_RX_UNIFIED = /"unified_asset_id"\s*:\s*(?:"(\d{5,})"|(\d{5,}))/;

function shihabMatchBgEfgNum(mehediStr, shihabRx) {
  const shihabM = mehediStr.match(shihabRx);
  return shihabM ? (shihabM[1] || shihabM[2] || "") : "";
}

function shihabStripBgQueryParamsRaw(shihabRawSearch, mehediStripSet) {
  if (!shihabRawSearch || shihabRawSearch.length <= 1) {
    return { shihabSearch: shihabRawSearch || "", mehediRemovedRange: false };
  }
  const shihabParts = shihabRawSearch.slice(1).split("&");
  const mehediKept = [];
  let shihabChanged = false;
  let mehediRemovedRange = false;
  for (let i = 0; i < shihabParts.length; i++) {
    const shihabSeg = shihabParts[i];
    if (!shihabSeg) continue;
    const mehediEq = shihabSeg.indexOf("=");
    const shihabKey = mehediEq >= 0 ? shihabSeg.slice(0, mehediEq) : shihabSeg;
    if (mehediStripSet.has(shihabKey)) {
      shihabChanged = true;
      if (shihabKey === "bytestart" || shihabKey === "byteend" || shihabKey === "range") {
        mehediRemovedRange = true;
      }
      continue;
    }
    mehediKept.push(shihabSeg);
  }
  if (!shihabChanged) {
    return { shihabSearch: shihabRawSearch, mehediRemovedRange: false };
  }
  return {
    shihabSearch: mehediKept.length > 0 ? "?" + mehediKept.join("&") : "",
    mehediRemovedRange
  };
}

function shihabNormalizeMediaStreamParsedUrl(shihabUrlObj) {
  if (!shihabUrlObj) return { shihabCleanUrl: "", mehediWasSliced: false };
  let mehediWasRangeSliced = false;
  const shihabHostLower = (shihabUrlObj.hostname || "").toLowerCase();
  const mehediIsGv = shihabHostLower.endsWith(".googlevideo.com") || shihabUrlObj.pathname.includes("/videoplayback");
  const shihabIsFbIg =
    shihabUrlObj.searchParams.has("efg") ||
    shihabHostLower.includes("fbcdn.net") ||
    shihabHostLower.includes("cdninstagram.com");

  if (mehediIsGv || shihabIsFbIg) {
    // Strip byte-slice params via raw query filtering so V8 URLSearchParams never re-encodes `efg=...==` into `%3D%3D`!
    const shihabStripRes = shihabStripBgQueryParamsRaw(shihabUrlObj.search, SHIHAB_BG_SLICE_STRIP_PARAMS);
    if (shihabStripRes.shihabSearch !== shihabUrlObj.search) {
      shihabUrlObj.search = shihabStripRes.shihabSearch;
    }
    if (shihabStripRes.mehediRemovedRange) {
      mehediWasRangeSliced = true;
    }
  }

  if (mehediIsGv && shihabUrlObj.searchParams.has("range")) {
    const mehediSignedParams = (shihabUrlObj.searchParams.get("sparams") || "").split(",");
    const shihabRangeSigned = mehediSignedParams.includes("range");
    if (!shihabRangeSigned) {
      const shihabGvRes = shihabStripBgQueryParamsRaw(shihabUrlObj.search, new Set(["range", "rn", "rbuf"]));
      if (shihabGvRes.shihabSearch !== shihabUrlObj.search) {
        shihabUrlObj.search = shihabGvRes.shihabSearch;
      }
      mehediWasRangeSliced = true;
    }
  }

  return {
    shihabCleanUrl: shihabUrlObj.toString(),
    mehediWasSliced: mehediWasRangeSliced
  };
}

function shihabNormalizeMediaStreamUrl(mehediRawUrl) {
  try {
    return shihabNormalizeMediaStreamParsedUrl(new URL(mehediRawUrl));
  } catch (shihabUrlErr) {
    return {
      shihabCleanUrl: mehediRawUrl,
      mehediWasSliced: false
    };
  }
}

// Decode Instagram / Facebook efg=<base64_json> parameter to extract asset ID, audio vs video role, and resolution
function mehediInspectParsedUrlMetadata(shihabParsed) {
  const mehediResult = {
    shihabClenBytes: -1,
    mehediTrackRole: "",
    shihabResolution: "",
    mehediGroupKey: "",
    shihabAltIds: [],
    shihabExtOverride: "",
    mehediIsGoogleVideo: false
  };
  if (!shihabParsed) return mehediResult;

  try {
    const mehediHost = shihabParsed.hostname.toLowerCase();

    if (mehediHost.endsWith(".googlevideo.com") || shihabParsed.pathname.includes("/videoplayback")) {
      mehediResult.mehediIsGoogleVideo = true;
      const shihabClen = parseInt(shihabParsed.searchParams.get("clen") || "-1", 10);
      if (shihabClen > 0) {
        mehediResult.shihabClenBytes = shihabClen;
      }
      const mehediItag = parseInt(shihabParsed.searchParams.get("itag") || "0", 10);
      if (mehediItag && SHIHAB_YOUTUBE_ITAG_MAP[mehediItag]) {
        const shihabSpec = SHIHAB_YOUTUBE_ITAG_MAP[mehediItag];
        mehediResult.shihabResolution = shihabSpec.mehediRes;
        mehediResult.mehediTrackRole = shihabSpec.shihabRole;
        mehediResult.shihabExtOverride = shihabSpec.mehediExt;
      } else {
        const mehediMime = (shihabParsed.searchParams.get("mime") || "").toLowerCase();
        if (mehediMime.startsWith("audio/")) {
          mehediResult.mehediTrackRole = "audio";
          mehediResult.shihabExtOverride = mehediMime.includes("mp4") ? "m4a" : "webm";
        } else if (mehediMime.startsWith("video/")) {
          mehediResult.mehediTrackRole = "video_only";
          mehediResult.shihabExtOverride = mehediMime.includes("webm") ? "webm" : "mp4";
        }
      }
      const shihabDocId = shihabParsed.searchParams.get("docid") || "";
      if (shihabDocId) {
        mehediResult.mehediGroupKey = `yt:${shihabDocId}`;
        mehediResult.shihabAltIds.push(shihabDocId, `yt:${shihabDocId}`);
      }
    }

    if (mehediHost.includes("licdn.com")) {
      const shihabLiAsset = shihabParsed.pathname.match(/\/playlist\/vid\/(?:v\d+\/)?([A-Za-z0-9_-]{6,})\//i);
      if (shihabLiAsset && shihabLiAsset[1]) {
        mehediResult.mehediGroupKey = `li:${shihabLiAsset[1]}`;
        mehediResult.shihabAltIds.push(shihabLiAsset[1], `li:${shihabLiAsset[1]}`);
      }
      if (/\/hls-manifest\b/i.test(shihabParsed.pathname)) {
        mehediResult.shihabExtOverride = "m3u8";
      }
    } else if (mehediHost.includes("twimg.com")) {
      const mehediTwAsset = shihabParsed.pathname.match(/\/(?:ext_tw_video|amplify_video|tweet_video)\/([A-Za-z0-9_-]+)\//i);
      if (mehediTwAsset && mehediTwAsset[1]) {
        mehediResult.mehediGroupKey = `twv:${mehediTwAsset[1]}`;
        mehediResult.shihabAltIds.push(mehediTwAsset[1], `twv:${mehediTwAsset[1]}`);
      }
    }

    const mehediEfgParam = shihabParsed.searchParams.get("efg");
    if (mehediEfgParam) {
      let shihabEfgStr = mehediEfgParam.trim();
      if (shihabEfgStr.includes("%")) {
        try { shihabEfgStr = decodeURIComponent(shihabEfgStr); } catch (_) {}
      }
      // Restore literal '+' turned into space by URLSearchParams.get() and URL-safe base64 chars
      const shihabB64 = shihabEfgStr.replace(/ /g, "+").replace(/-/g, "+").replace(/_/g, "/").replace(/\s+/g, "");
      const mehediPadded = shihabB64 + "=".repeat((4 - (shihabB64.length % 4)) % 4);
      const shihabDecodedStr = atob(mehediPadded);
      let mehediEfgObj = null;
      try { mehediEfgObj = JSON.parse(shihabDecodedStr); } catch (_) {}
      const shihabXpvId = shihabMatchBgEfgNum(shihabDecodedStr, SHIHAB_BG_EFG_RX_XPV) || shihabMatchBgEfgNum(shihabDecodedStr, SHIHAB_BG_EFG_RX_XPV_OVR) || (mehediEfgObj && mehediEfgObj.xpv_asset_id ? String(mehediEfgObj.xpv_asset_id) : "");
      const mehediVidId = shihabMatchBgEfgNum(shihabDecodedStr, SHIHAB_BG_EFG_RX_VID) || shihabMatchBgEfgNum(shihabDecodedStr, SHIHAB_BG_EFG_RX_MEDIA) || (mehediEfgObj && mehediEfgObj.video_id ? String(mehediEfgObj.video_id) : "");
      const shihabAstId = shihabMatchBgEfgNum(shihabDecodedStr, SHIHAB_BG_EFG_RX_AST) || shihabMatchBgEfgNum(shihabDecodedStr, SHIHAB_BG_EFG_RX_UNIFIED) || (mehediEfgObj && mehediEfgObj.asset_id ? String(mehediEfgObj.asset_id) : "");
      if (shihabXpvId) {
        mehediResult.mehediGroupKey = `asset:${shihabXpvId}`;
        mehediResult.shihabAltIds.push(shihabXpvId, `asset:${shihabXpvId}`);
      }
      if (mehediVidId) {
        if (!mehediResult.mehediGroupKey) {
          mehediResult.mehediGroupKey = `vid:${mehediVidId}`;
        }
        mehediResult.shihabAltIds.push(mehediVidId, `vid:${mehediVidId}`);
      }
      if (shihabAstId) {
        if (!mehediResult.mehediGroupKey) {
          mehediResult.mehediGroupKey = `asset:${shihabAstId}`;
        }
        mehediResult.shihabAltIds.push(shihabAstId, `asset:${shihabAstId}`);
      }
      if (mehediEfgObj && typeof mehediEfgObj === "object") {
        const mehediTag = String(mehediEfgObj.vencode_tag || mehediEfgObj.encode_tag || "").toLowerCase();
        if (mehediTag) {
          const shihabIsPathWebm = /\.webm$/i.test(shihabParsed.pathname || "");
          const shihabLooksLikeVideoCodecTag =
            mehediTag.includes("video") || mehediTag.includes("h264") || mehediTag.includes("h265") ||
            mehediTag.includes("hevc") || mehediTag.includes("avc1") || mehediTag.includes("vp9") ||
            mehediTag.includes("vp09") || mehediTag.includes("av1") || mehediTag.includes("av01") ||
            /_q\d0/.test(mehediTag);
          // Check progressive FIRST so muxed tags like `xpv_progressive_h264_aac` are NEVER misclassified as audio!
          if (mehediTag.includes("progressive") || mehediTag.startsWith("svr_") || mehediTag.startsWith("sve_")) {
            mehediResult.mehediTrackRole = "progressive";
            if (!shihabIsPathWebm) mehediResult.shihabExtOverride = "mp4";
          } else if (
            mehediTag.includes("audio") || mehediTag.includes("heaac") || mehediTag.includes("aac") || mehediTag.includes("opus") ||
            (mehediTag.endsWith("_abr") && !shihabLooksLikeVideoCodecTag && !/\d{3,4}p/.test(mehediTag))
          ) {
            mehediResult.mehediTrackRole = "audio";
            if (!shihabIsPathWebm) mehediResult.shihabExtOverride = "m4a";
          } else if (mehediTag.includes("dash") || shihabLooksLikeVideoCodecTag) {
            mehediResult.mehediTrackRole = "video_only";
            if (!shihabIsPathWebm) mehediResult.shihabExtOverride = "mp4";
          }

          const shihabResInTag = mehediTag.match(/(?:^|[_.-])(2160p|1440p|1080p|720p|640p|540p|480p|360p|320p|240p|144p)(?:$|[_.-])/i);
          if (shihabResInTag) {
            mehediResult.shihabResolution = shihabResInTag[1].toLowerCase();
          } else {
            const mehediDimsInTag = mehediTag.match(/(\d{3,4})x(\d{3,4})/);
            if (mehediDimsInTag) {
              mehediResult.shihabResolution = shihabHeightRatingFromDimensions(
                parseInt(mehediDimsInTag[1], 10),
                parseInt(mehediDimsInTag[2], 10)
              );
            }
          }
        }
      }
    }

    if (!mehediResult.shihabResolution) {
      const shihabPathDims = shihabParsed.pathname.match(/\/(\d{3,4})x(\d{3,4})\//);
      if (shihabPathDims) {
        mehediResult.shihabResolution = shihabHeightRatingFromDimensions(
          parseInt(shihabPathDims[1], 10),
          parseInt(shihabPathDims[2], 10)
        );
      } else {
        const mehediPathP = shihabParsed.pathname.match(/(?:^|[^0-9])(2160p|1440p|1080p|720p|640p|540p|480p|360p|240p|144p)(?:[^0-9]|$)/i);
        if (mehediPathP) {
          mehediResult.shihabResolution = mehediPathP[1].toLowerCase();
        }
      }
    }
  } catch (mehediInspectErr) {
    // Ignore decode errors
  }

  return mehediResult;
}

function mehediInspectUrlQueryMetadata(shihabCleanUrl) {
  try {
    return mehediInspectParsedUrlMetadata(new URL(shihabCleanUrl));
  } catch (_) {
    return {
      shihabClenBytes: -1,
      mehediTrackRole: "",
      shihabResolution: "",
      mehediGroupKey: "",
      shihabAltIds: [],
      shihabExtOverride: "",
      mehediIsGoogleVideo: false
    };
  }
}

// Parse ISO-BMFF (MP4/M4A/fMP4) or WebM header bytes (first 32 KB) to determine exact resolution & video vs audio tracks!
function shihabParseBinaryContainerHeader(mehediBytes) {
  const shihabOut = {
    shihabHasVideo: false,
    mehediHasAudio: false,
    shihabIsDrm: false,
    mehediWidth: 0,
    shihabHeight: 0
  };
  if (!mehediBytes || mehediBytes.length < 16) return shihabOut;

  // 1) WebM / Matroska EBML magic: 1A 45 DF A3
  // Strictly restrict header scan to real Tracks (16 54 AE 6B) before real Cluster (1F 43 B6 75) —
  // rejecting SeekID (53 AB 84) references inside SeekHead so mkvmerge/DASH WebM files never stop early or miss DRM!
  if (mehediBytes[0] === 0x1a && mehediBytes[1] === 0x45 && mehediBytes[2] === 0xdf && mehediBytes[3] === 0xa3) {
    let shihabTracksStart = -1;
    let mehediScanEnd = mehediBytes.length - 6;
    const shihabIsSeekIdRef = (shihabIdx) =>
      shihabIdx >= 3 &&
      mehediBytes[shihabIdx - 3] === 0x53 &&
      mehediBytes[shihabIdx - 2] === 0xab &&
      (mehediBytes[shihabIdx - 1] === 0x84 || mehediBytes[shihabIdx - 1] === 0x82);
    const shihabHasValidEbmlSizeByte = (shihabIdx) =>
      shihabIdx + 4 < mehediBytes.length && mehediBytes[shihabIdx + 4] !== 0x00;

    for (let shihabS = 4; shihabS < mehediBytes.length - 4; shihabS++) {
      if (shihabTracksStart < 0 &&
          mehediBytes[shihabS] === 0x16 && mehediBytes[shihabS + 1] === 0x54 &&
          mehediBytes[shihabS + 2] === 0xae && mehediBytes[shihabS + 3] === 0x6b &&
          !shihabIsSeekIdRef(shihabS) && shihabHasValidEbmlSizeByte(shihabS)) {
        shihabTracksStart = shihabS + 4;
      } else if (mehediBytes[shihabS] === 0x1f && mehediBytes[shihabS + 1] === 0x43 &&
                 mehediBytes[shihabS + 2] === 0xb6 && mehediBytes[shihabS + 3] === 0x75 &&
                 !shihabIsSeekIdRef(shihabS) && shihabHasValidEbmlSizeByte(shihabS)) {
        mehediScanEnd = Math.min(mehediScanEnd, shihabS);
        break;
      }
    }
    const mehediLoopStart = shihabTracksStart >= 0 ? shihabTracksStart : 4;
    for (let mehediI = mehediLoopStart; mehediI < mehediScanEnd; mehediI++) {
      // TrackType element (0x83, size 0x81, val 1=video, 2=audio)
      if (mehediBytes[mehediI] === 0x83 && mehediBytes[mehediI + 1] === 0x81) {
        if (mehediBytes[mehediI + 2] === 1) shihabOut.shihabHasVideo = true;
        else if (mehediBytes[mehediI + 2] === 2) shihabOut.mehediHasAudio = true;
      }
      // PixelWidth (0xB0)
      if (mehediBytes[mehediI] === 0xb0 && (mehediBytes[mehediI + 1] === 0x82 || mehediBytes[mehediI + 1] === 0x81)) {
        const shihabLen = mehediBytes[mehediI + 1] & 0x7f;
        const mehediW = shihabLen === 2 ? ((mehediBytes[mehediI + 2] << 8) | mehediBytes[mehediI + 3]) : mehediBytes[mehediI + 2];
        if (mehediW >= 64 && mehediW <= 8192 && shihabOut.mehediWidth === 0) shihabOut.mehediWidth = mehediW;
      }
      // PixelHeight (0xBA)
      if (mehediBytes[mehediI] === 0xba && (mehediBytes[mehediI + 1] === 0x82 || mehediBytes[mehediI + 1] === 0x81)) {
        const shihabLen = mehediBytes[mehediI + 1] & 0x7f;
        const mehediH = shihabLen === 2 ? ((mehediBytes[mehediI + 2] << 8) | mehediBytes[mehediI + 3]) : mehediBytes[mehediI + 2];
        if (mehediH >= 64 && mehediH <= 8192 && shihabOut.shihabHeight === 0) shihabOut.shihabHeight = mehediH;
      }
      // ContentEncoding (0x6D80) ONLY marks DRM if inside Tracks AND contains ContentEncryption (0x5035) or ContentEncKeyID (0x47E2)
      if (shihabTracksStart >= 0 && mehediBytes[mehediI] === 0x6d && mehediBytes[mehediI + 1] === 0x80) {
        const shihabSubEnd = Math.min(mehediScanEnd, mehediI + 64);
        for (let shihabJ = mehediI + 2; shihabJ < shihabSubEnd - 1; shihabJ++) {
          if ((mehediBytes[shihabJ] === 0x50 && mehediBytes[shihabJ + 1] === 0x35) ||
              (mehediBytes[shihabJ] === 0x47 && mehediBytes[shihabJ + 1] === 0xe2)) {
            shihabOut.shihabIsDrm = true;
            break;
          }
        }
      }
    }
    return shihabOut;
  }

  // 2) ISO-BMFF (MP4 / M4A / MOV / fMP4) recursive box walker
  const mehediView = new DataView(mehediBytes.buffer, mehediBytes.byteOffset, mehediBytes.byteLength);

  function mehediWalkBoxes(shihabStart, mehediLimit) {
    let shihabPos = shihabStart;
    while (shihabPos + 8 <= mehediLimit && shihabPos + 8 <= mehediBytes.length) {
      let mehediBoxSize = mehediView.getUint32(shihabPos, false);
      const shihabType = String.fromCharCode(
        mehediBytes[shihabPos + 4],
        mehediBytes[shihabPos + 5],
        mehediBytes[shihabPos + 6],
        mehediBytes[shihabPos + 7]
      );
      let mehediHdrLen = 8;
      if (mehediBoxSize === 1) {
        if (shihabPos + 16 > mehediBytes.length) break;
        const shihabHi = mehediView.getUint32(shihabPos + 8, false);
        const mehediLo = mehediView.getUint32(shihabPos + 12, false);
        mehediBoxSize = (shihabHi * 4294967296) + mehediLo;
        mehediHdrLen = 16;
      } else if (mehediBoxSize === 0) {
        mehediBoxSize = mehediLimit - shihabPos;
      }
      if (mehediBoxSize < mehediHdrLen) break;

      const shihabBoxEnd = Math.min(mehediLimit, Math.min(mehediBytes.length, shihabPos + mehediBoxSize));

      if (shihabType === "pssh" || shihabType === "sinf" || shihabType === "encv" || shihabType === "enca") {
        shihabOut.shihabIsDrm = true;
      } else if (shihabType === "hdlr" && shihabPos + mehediHdrLen + 12 <= mehediBytes.length) {
        const mehediSub = String.fromCharCode(
          mehediBytes[shihabPos + mehediHdrLen + 8],
          mehediBytes[shihabPos + mehediHdrLen + 9],
          mehediBytes[shihabPos + mehediHdrLen + 10],
          mehediBytes[shihabPos + mehediHdrLen + 11]
        );
        if (mehediSub === "vide") shihabOut.shihabHasVideo = true;
        else if (mehediSub === "soun") shihabOut.mehediHasAudio = true;
      } else if (shihabType === "tkhd" && shihabPos + mehediHdrLen + 84 <= mehediBytes.length) {
        const shihabVer = mehediBytes[shihabPos + mehediHdrLen];
        const mehediWidthOffset = shihabPos + mehediHdrLen + (shihabVer === 1 ? 88 : 76);
        if (mehediWidthOffset + 8 <= mehediBytes.length) {
          let shihabFixedW = mehediView.getUint32(mehediWidthOffset, false) >>> 16;
          let mehediFixedH = mehediView.getUint32(mehediWidthOffset + 4, false) >>> 16;
          // Apply 90/270-degree tkhd rotation matrix (36 bytes immediately preceding width) so portrait MP4s match <video>.videoWidth/Height
          const shihabMatOff = mehediWidthOffset - 36;
          if (shihabMatOff >= shihabPos + mehediHdrLen && shihabMatOff + 20 <= mehediBytes.length) {
            const mehediMatA = mehediView.getInt32(shihabMatOff, false);
            const mehediMatB = mehediView.getInt32(shihabMatOff + 4, false);
            const mehediMatC = mehediView.getInt32(shihabMatOff + 12, false);
            const mehediMatD = mehediView.getInt32(shihabMatOff + 16, false);
            if (mehediMatA === 0 && mehediMatD === 0 && mehediMatB !== 0 && mehediMatC !== 0) {
              const shihabTmpW = shihabFixedW;
              shihabFixedW = mehediFixedH;
              mehediFixedH = shihabTmpW;
            }
          }
          if (shihabFixedW > 0 && mehediFixedH > 0) {
            shihabOut.mehediWidth = shihabFixedW;
            shihabOut.shihabHeight = mehediFixedH;
          }
        }
      } else if (shihabType === "stsd" && shihabPos + mehediHdrLen + 16 <= mehediBytes.length) {
        const mehediEntryFourCc = String.fromCharCode(
          mehediBytes[shihabPos + mehediHdrLen + 12],
          mehediBytes[shihabPos + mehediHdrLen + 13],
          mehediBytes[shihabPos + mehediHdrLen + 14],
          mehediBytes[shihabPos + mehediHdrLen + 15]
        );
        if (mehediEntryFourCc === "encv" || mehediEntryFourCc === "enca") {
          shihabOut.shihabIsDrm = true;
        }
      } else if (SHIHAB_CONTAINER_BOX_TYPES.has(shihabType)) {
        mehediWalkBoxes(shihabPos + mehediHdrLen, shihabBoxEnd);
      }

      if (shihabPos + mehediBoxSize > mehediBytes.length) {
        break;
      }
      shihabPos += mehediBoxSize;
    }
  }

  mehediWalkBoxes(0, mehediBytes.length);
  return shihabOut;
}

const shihabBinaryProbeQueue = [];
const shihabProbeQueuedCountByTab = new Map();
let shihabProbeActiveCount = 0;

function shihabClearQueuedProbesForTab(mehediTabId) {
  if (typeof mehediTabId !== "number") return;
  shihabProbeQueuedCountByTab.delete(mehediTabId);
  for (let i = shihabBinaryProbeQueue.length - 1; i >= 0; i--) {
    if (shihabBinaryProbeQueue[i] && shihabBinaryProbeQueue[i].mehediTabId === mehediTabId) {
      shihabBinaryProbeQueue.splice(i, 1);
    }
  }
}

function shihabDrainBinaryProbeQueue() {
  while (shihabProbeActiveCount < SHIHAB_PROBE_MAX_CONCURRENCY && shihabBinaryProbeQueue.length > 0) {
    const shihabJob = shihabBinaryProbeQueue.shift();
    if (!shihabJob) continue;
    const prevCnt = shihabProbeQueuedCountByTab.get(shihabJob.mehediTabId) || 0;
    if (prevCnt <= 1) shihabProbeQueuedCountByTab.delete(shihabJob.mehediTabId);
    else shihabProbeQueuedCountByTab.set(shihabJob.mehediTabId, prevCnt - 1);

    shihabProbeActiveCount++;
    mehediProbeStreamBinaryHeaderOnce(shihabJob.shihabStreamRecord, shihabJob.mehediTabId)
      .catch(() => {})
      .finally(() => {
        shihabProbeActiveCount = Math.max(0, shihabProbeActiveCount - 1);
        shihabDrainBinaryProbeQueue();
      });
  }
}

function shihabEnqueueBinaryHeaderProbe(shihabStreamRecord, mehediTabId) {
  if (!shihabStreamRecord || !shihabStreamRecord.shihabStreamUrl) return;
  const shihabUrl = shihabStreamRecord.shihabStreamUrl;
  if (shihabStreamRecord.shihabExt === "m3u8" || shihabIsAlwaysBlockedSsrfUrl(shihabUrl)) return;
  const shihabKnownTabUrl =
    typeof mehediTabId === "number" && mehediTabId >= 0
      ? (shihabRuntimeState.shihabLastMainUrlByTab.get(mehediTabId) || "")
      : "";
  if (shihabKnownTabUrl && shihabIsDisallowedPrivateOrLocalUrl(shihabUrl, shihabIsRoutablePrivateLanUrl(shihabKnownTabUrl))) {
    return;
  }
  if (shihabRuntimeState.mehediContainerProbeCache.has(shihabUrl)) {
    const mehediCached = shihabRuntimeState.mehediContainerProbeCache.get(shihabUrl);
    if (mehediCached && !mehediCached.shihabProbeStatus) {
      shihabApplyProbeResultToStream(shihabStreamRecord, mehediCached);
      return;
    }
    if (mehediCached && mehediCached.shihabProbeStatus === "inflight" && (Date.now() - mehediCached.mehediAtMs) < 12000) {
      return;
    }
    if (mehediCached && mehediCached.shihabProbeStatus === "failed" && (Date.now() - mehediCached.mehediAtMs) < 20000) {
      return;
    }
    shihabRuntimeState.mehediContainerProbeCache.delete(shihabUrl);
  }
  const shihabTabQueued = shihabProbeQueuedCountByTab.get(mehediTabId) || 0;
  if (shihabTabQueued >= SHIHAB_PROBE_MAX_QUEUED_PER_TAB) return;
  shihabProbeQueuedCountByTab.set(mehediTabId, shihabTabQueued + 1);
  shihabBinaryProbeQueue.push({ shihabStreamRecord, mehediTabId });
  shihabDrainBinaryProbeQueue();
}

// Probe first 32 KB of a media stream to resolve exact Content-Range total size, resolution, and audio/video tracks
async function mehediProbeStreamBinaryHeaderOnce(shihabStreamRecord, mehediTabId) {
  const shihabUrl = shihabStreamRecord.shihabStreamUrl;
  if (!shihabUrl || shihabStreamRecord.shihabExt === "m3u8" || shihabIsAlwaysBlockedSsrfUrl(shihabUrl)) return;

  const shihabAuthTabUrl = await shihabResolveAuthoritativeTabUrl(mehediTabId);
  const shihabAllowRoutablePrivateLan = shihabIsRoutablePrivateLanUrl(shihabAuthTabUrl);
  if (shihabIsDisallowedPrivateOrLocalUrl(shihabUrl, shihabAllowRoutablePrivateLan)) return;

  if (shihabRuntimeState.mehediContainerProbeCache.has(shihabUrl)) {
    const mehediCached = shihabRuntimeState.mehediContainerProbeCache.get(shihabUrl);
    if (mehediCached && !mehediCached.shihabProbeStatus) {
      shihabApplyProbeResultToStream(shihabStreamRecord, mehediCached);
      return;
    }
    if (mehediCached && mehediCached.shihabProbeStatus === "inflight" && (Date.now() - mehediCached.mehediAtMs) < 12000) {
      return;
    }
    if (mehediCached && mehediCached.shihabProbeStatus === "failed" && (Date.now() - mehediCached.mehediAtMs) < 20000) {
      return;
    }
  }

  // Reserve slot as "inflight" (distinct from "failed" so ↻ re-track in another tab never clears an active reservation!)
  shihabRuntimeState.mehediContainerProbeCache.set(shihabUrl, { shihabProbeStatus: "inflight", mehediAtMs: Date.now() });
  if (shihabRuntimeState.mehediContainerProbeCache.size > 300) {
    const shihabOldest = shihabRuntimeState.mehediContainerProbeCache.keys().next().value;
    shihabRuntimeState.mehediContainerProbeCache.delete(shihabOldest);
  }

  try {
    const mehediIsGv = shihabStreamRecord.mehediIsGoogleVideo;
    const shihabProbeUrl = mehediIsGv
      ? (shihabUrl + (shihabUrl.includes("?") ? "&" : "?") + "range=0-32767")
      : shihabUrl;
    const mehediController = new AbortController();
    const shihabTimeout = setTimeout(() => mehediController.abort(), 5000);
    const mehediFetchHeaders = mehediIsGv ? {} : { Range: "bytes=0-32767" };
    const shihabAllowCreds = shihabCanIncludeCredentialsForBgFetch(
      shihabUrl,
      mehediTabId,
      shihabStreamRecord.mehediOmitCookies,
      shihabAuthTabUrl
    );

    const shihabResp = await shihabSafeBgFetch(shihabProbeUrl, {
      method: "GET",
      headers: mehediFetchHeaders,
      credentials: shihabAllowCreds ? "include" : "omit",
      signal: mehediController.signal,
      allowRoutablePrivateLan: shihabAllowRoutablePrivateLan
    }, 5);

    if (!shihabResp.ok && shihabResp.status !== 206) {
      clearTimeout(shihabTimeout);
      shihabRuntimeState.mehediContainerProbeCache.set(shihabUrl, { shihabProbeStatus: "failed", mehediAtMs: Date.now() });
      return;
    }

    let mehediResolvedTotal = -1;
    const shihabContentRange = shihabResp.headers.get("content-range") || "";
    if (shihabContentRange) {
      const mehediSlash = shihabContentRange.lastIndexOf("/");
      if (mehediSlash > 0) {
        const shihabParsedTotal = parseInt(shihabContentRange.slice(mehediSlash + 1).trim(), 10);
        if (shihabParsedTotal > 0) mehediResolvedTotal = shihabParsedTotal;
      }
    } else if (shihabResp.status === 200 && !mehediIsGv) {
      const mehediCl = parseInt(shihabResp.headers.get("content-length") || "-1", 10);
      if (mehediCl > 0) mehediResolvedTotal = mehediCl;
    }

    const shihabChunks = [];
    let mehediAccum = 0;
    if (shihabResp.body && typeof shihabResp.body.getReader === "function") {
      const shihabReader = shihabResp.body.getReader();
      while (mehediAccum < 32768) {
        const { done: mehediDone, value: shihabVal } = await shihabReader.read();
        if (mehediDone || !shihabVal) break;
        shihabChunks.push(shihabVal);
        mehediAccum += shihabVal.byteLength;
      }
      try { await shihabReader.cancel(); } catch (_) {}
    } else {
      const mehediAb = await shihabResp.arrayBuffer();
      shihabChunks.push(new Uint8Array(mehediAb, 0, Math.min(32768, mehediAb.byteLength)));
      mehediAccum = shihabChunks[0].byteLength;
    }
    clearTimeout(shihabTimeout);

    const mehediMerged = new Uint8Array(mehediAccum);
    let shihabCursor = 0;
    for (const mehediPart of shihabChunks) {
      mehediMerged.set(mehediPart, shihabCursor);
      shihabCursor += mehediPart.byteLength;
    }

    const shihabParsedHdr = shihabParseBinaryContainerHeader(mehediMerged);
    shihabParsedHdr.mehediTotalBytes = mehediResolvedTotal;
    shihabRuntimeState.mehediContainerProbeCache.set(shihabUrl, shihabParsedHdr);

    shihabApplyProbeResultToStream(shihabStreamRecord, shihabParsedHdr);
    shihabPushUpdatedStreamsToTab(mehediTabId);
  } catch (mehediProbeErr) {
    shihabRuntimeState.mehediContainerProbeCache.set(shihabUrl, { shihabProbeStatus: "failed", mehediAtMs: Date.now() });
    // Ignore CORS / network probe failures; URL/manifest metadata still applies
  }
}

function shihabApplyProbeResultToStream(mehediRecord, shihabProbe) {
  if (!mehediRecord || !shihabProbe) return;
  if (shihabProbe.shihabIsDrm) {
    mehediRecord.shihabIsDrm = true;
    return;
  }
  if (shihabProbe.mehediTotalBytes > 0 && (mehediRecord.shihabSizeBytes <= 0 || !mehediRecord.shihabExactSizeKnown)) {
    mehediRecord.shihabSizeBytes = shihabProbe.mehediTotalBytes;
    mehediRecord.shihabExactSizeKnown = true;
  }
  if (shihabProbe.mehediWidth > 0 && shihabProbe.shihabHeight > 0) {
    mehediRecord.shihabWidth = shihabProbe.mehediWidth;
    mehediRecord.mehediHeight = shihabProbe.shihabHeight;
    if (!mehediRecord.shihabResolution) {
      mehediRecord.shihabResolution = shihabHeightRatingFromDimensions(shihabProbe.mehediWidth, shihabProbe.shihabHeight);
    }
  }
  if (shihabProbe.shihabHasVideo && shihabProbe.mehediHasAudio) {
    mehediRecord.mehediTrackRole = "progressive";
  } else if (shihabProbe.shihabHasVideo && !shihabProbe.mehediHasAudio) {
    mehediRecord.mehediTrackRole = "video_only";
  } else if (!shihabProbe.shihabHasVideo && shihabProbe.mehediHasAudio) {
    mehediRecord.mehediTrackRole = "audio";
    if (mehediRecord.shihabExt === "mp4") {
      mehediRecord.shihabExt = "m4a";
    }
  }
}

// Expand HLS master playlists (#EXT-X-STREAM-INF) into explicit 1080p / 720p / 480p / Audio entries!
// Only marks master expanded AFTER successful variant extraction (scoped per-tab so failures never poison future attempts!)
async function shihabExpandHlsMasterPlaylistOnce(mehediMasterUrl, shihabTabId, shihabMasterRecord) {
  if (!mehediMasterUrl || typeof shihabTabId !== "number" || shihabTabId < 0) return;
  if (shihabIsAlwaysBlockedSsrfUrl(mehediMasterUrl)) return;
  const shihabTabExpandedSet = shihabGetExpandedHlsSetForTab(shihabTabId);
  const mehediInFlightKey = `${shihabTabId}|${mehediMasterUrl}`;
  if (shihabTabExpandedSet.has(mehediMasterUrl) || shihabRuntimeState.shihabHlsExpandingInFlight.has(mehediInFlightKey)) {
    return;
  }
  shihabRuntimeState.shihabHlsExpandingInFlight.add(mehediInFlightKey);

  try {
    const shihabAuthTabUrl = await shihabResolveAuthoritativeTabUrl(shihabTabId);
    const shihabAllowRoutablePrivateLan = shihabIsRoutablePrivateLanUrl(shihabAuthTabUrl);
    if (shihabIsDisallowedPrivateOrLocalUrl(mehediMasterUrl, shihabAllowRoutablePrivateLan)) return;
    const mehediController = new AbortController();
    const shihabTimer = setTimeout(() => mehediController.abort(), 6000);
    const shihabAllowCreds = shihabCanIncludeCredentialsForBgFetch(
      mehediMasterUrl,
      shihabTabId,
      Boolean(shihabMasterRecord && shihabMasterRecord.mehediOmitCookies),
      shihabAuthTabUrl
    );
    let mehediResp = null;
    try {
      mehediResp = await shihabSafeBgFetch(mehediMasterUrl, {
        credentials: shihabAllowCreds ? "include" : "omit",
        signal: mehediController.signal,
        allowRoutablePrivateLan: shihabAllowRoutablePrivateLan
      }, 5);
    } finally {
      clearTimeout(shihabTimer);
    }
    if (!mehediResp || !mehediResp.ok) return;
    // Cap HLS playlist text read at 512 KB so mislabeled binary files never exhaust Service Worker memory
    let shihabText = "";
    const shihabCl = parseInt((mehediResp.headers && typeof mehediResp.headers.get === "function" ? mehediResp.headers.get("content-length") : "") || "-1", 10);
    if (shihabCl > 524288) return;
    if (mehediResp.body && typeof mehediResp.body.getReader === "function") {
      const shihabReader = mehediResp.body.getReader();
      const mehediParts = [];
      let shihabTotal = 0;
      while (shihabTotal < 524288) {
        const { done: mehediDone, value: shihabChunk } = await shihabReader.read();
        if (mehediDone || !shihabChunk) break;
        mehediParts.push(shihabChunk);
        shihabTotal += shihabChunk.byteLength;
      }
      try { await shihabReader.cancel(); } catch (_) {}
      const shihabMerged = new Uint8Array(shihabTotal);
      let mehediOff = 0;
      for (const shihabP of mehediParts) {
        shihabMerged.set(shihabP, mehediOff);
        mehediOff += shihabP.byteLength;
      }
      shihabText = SHIHAB_UTF8_DECODER.decode(shihabMerged);
    } else {
      shihabText = await mehediResp.text();
    }
    if (!shihabText) return;
    if (shihabIsHlsManifestEncrypted(shihabText)) {
      // Mark master record DRM so it is filtered out from downloadable streams
      if (shihabMasterRecord) {
        shihabMasterRecord.shihabIsDrm = true;
        shihabSchedulePersistTabStreams();
        shihabPushUpdatedStreamsToTab(shihabTabId);
      }
      return;
    }
    if (!shihabText.includes("#EXT-X-STREAM-INF")) return;

    const mehediLines = shihabText.split(/\r?\n/).map((shihabL) => shihabL.trim()).filter(Boolean);
    const shihabAudioGroups = new Map();

    for (const mehediLine of mehediLines) {
      if (mehediLine.startsWith("#EXT-X-MEDIA:") && /TYPE=AUDIO/i.test(mehediLine)) {
        const shihabGrp = (mehediLine.match(/GROUP-ID="([^"]+)"/i) || [])[1];
        const mehediUri = (mehediLine.match(/URI="([^"]+)"/i) || [])[1];
        if (shihabGrp && mehediUri) {
          try {
            const shihabAbsAud = new URL(mehediUri, mehediMasterUrl).toString();
            if (!shihabIsDisallowedPrivateOrLocalUrl(shihabAbsAud, shihabAllowRoutablePrivateLan) && (!shihabAudioGroups.has(shihabGrp) || /DEFAULT=YES/i.test(mehediLine))) {
              shihabAudioGroups.set(shihabGrp, shihabAbsAud);
            }
          } catch (_) {}
        }
      }
    }

    const mehediMasterGroupKey =
      (shihabMasterRecord && shihabMasterRecord.shihabGroupKey) ||
      `hls:${shihabCanonicalHlsGroupUrl(mehediMasterUrl)}`;
    const shihabMasterFrameId = shihabMasterRecord && typeof shihabMasterRecord.shihabFrameId === "number"
      ? shihabMasterRecord.shihabFrameId
      : 0;
    const mehediMasterReferer = (shihabMasterRecord && shihabMasterRecord.mehediCapturedReferer) || "";
    const shihabMasterOrigin = (shihabMasterRecord && shihabMasterRecord.shihabOrigin) || "";
    const mehediMasterOmit = shihabMasterRecord ? shihabMasterRecord.mehediOmitCookies : undefined;

    let mehediAddedAny = false;
    for (let shihabI = 0; shihabI < mehediLines.length; shihabI++) {
      const mehediInf = mehediLines[shihabI];
      if (!mehediInf.startsWith("#EXT-X-STREAM-INF")) continue;

      let shihabUriIdx = shihabI + 1;
      while (shihabUriIdx < mehediLines.length && mehediLines[shihabUriIdx].startsWith("#")) {
        if (mehediLines[shihabUriIdx].startsWith("#EXT-X-STREAM-INF")) break;
        shihabUriIdx++;
      }
      if (shihabUriIdx >= mehediLines.length || mehediLines[shihabUriIdx].startsWith("#")) {
        shihabI = shihabUriIdx - 1;
        continue;
      }
      const shihabNextUri = mehediLines[shihabUriIdx];
      shihabI = shihabUriIdx;

      let mehediVariantUrl = "";
      try {
        mehediVariantUrl = new URL(shihabNextUri, mehediMasterUrl).toString();
      } catch (_) {
        continue;
      }
      if (shihabIsDisallowedPrivateOrLocalUrl(mehediVariantUrl, shihabAllowRoutablePrivateLan)) {
        continue;
      }

      const shihabResAttr = mehediInf.match(/RESOLUTION=(\d+)x(\d+)/i);
      const mehediW = shihabResAttr ? parseInt(shihabResAttr[1], 10) : 0;
      const shihabH = shihabResAttr ? parseInt(shihabResAttr[2], 10) : 0;
      const mehediBwMatch = mehediInf.match(/BANDWIDTH=(\d+)/i);
      const shihabBw = mehediBwMatch ? parseInt(mehediBwMatch[1], 10) : 0;
      const mehediAudGrp = (mehediInf.match(/AUDIO="([^"]+)"/i) || [])[1] || "";
      const shihabPairedAudUrl = mehediAudGrp ? (shihabAudioGroups.get(mehediAudGrp) || "") : "";

      // Mark variant & paired audio URLs derived from an observed master playlist in this tab so selecting
      // any quality variant on arbitrary CDNs retains required session cookies cleanly.
      const shihabMasterObserved = shihabIsUrlObservedInTab(
        shihabTabId,
        mehediMasterUrl,
        shihabNormalizeMediaStreamUrl(mehediMasterUrl).shihabCleanUrl
      );
      if (shihabMasterObserved) {
        shihabRecordObservedWebRequestUrl(shihabTabId, mehediVariantUrl, shihabNormalizeMediaStreamUrl(mehediVariantUrl).shihabCleanUrl);
        if (shihabPairedAudUrl) {
          shihabRecordObservedWebRequestUrl(shihabTabId, shihabPairedAudUrl, shihabNormalizeMediaStreamUrl(shihabPairedAudUrl).shihabCleanUrl);
        }
      }

      shihabUpsertTabStreamRecord(shihabTabId, {
        shihabStreamUrl: mehediVariantUrl,
        mehediMimeType: "application/vnd.apple.mpegurl",
        shihabExt: "m3u8",
        shihabSizeBytes: -1,
        mehediTrackRole: shihabPairedAudUrl ? "video_only" : "progressive",
        shihabWidth: mehediW,
        mehediHeight: shihabH,
        shihabResolution: shihabHeightRatingFromDimensions(mehediW, shihabH),
        mehediBandwidth: shihabBw,
        shihabGroupKey: mehediMasterGroupKey,
        mehediAltIds: [mehediMasterGroupKey, mehediMasterUrl],
        mehediAudioCompanionUrl: shihabPairedAudUrl,
        mehediParentMasterUrl: mehediMasterUrl,
        shihabFrameId: shihabMasterFrameId,
        mehediCapturedReferer: mehediMasterReferer,
        shihabOrigin: shihabMasterOrigin,
        mehediOmitCookies: mehediMasterOmit,
        shihabSkipBinaryProbe: true
      });
      mehediAddedAny = true;
    }

    if (mehediAddedAny) {
      shihabTabExpandedSet.add(mehediMasterUrl);
      while (shihabTabExpandedSet.size > SHIHAB_MAX_EXPANDED_HLS_PER_TAB) {
        shihabTabExpandedSet.delete(shihabTabExpandedSet.values().next().value);
      }
      if (shihabMasterRecord && !shihabMasterRecord.shihabGroupKey) {
        shihabMasterRecord.shihabGroupKey = mehediMasterGroupKey;
      }
      shihabPushUpdatedStreamsToTab(shihabTabId);
    }
  } catch (_) {
  } finally {
    shihabRuntimeState.shihabHlsExpandingInFlight.delete(mehediInFlightKey);
  }
}

function shihabUpsertTabStreamRecord(mehediTabId, shihabIncoming) {
  if (typeof mehediTabId !== "number" || mehediTabId < 0 || !shihabIncoming || !shihabIncoming.shihabStreamUrl) {
    return null;
  }
  if (shihabIsPoisonedYouTubeWebUrl(shihabIncoming.shihabStreamUrl)) {
    return null;
  }

  let mehediTabStreams = shihabRuntimeState.mehediDetectedStreamsByTab.get(mehediTabId);
  if (!mehediTabStreams) {
    mehediTabStreams = [];
    shihabRuntimeState.mehediDetectedStreamsByTab.set(mehediTabId, mehediTabStreams);
  }

  const shihabUrlMeta = mehediInspectUrlQueryMetadata(shihabIncoming.shihabStreamUrl);
  const shihabNormHdrUrl = shihabNormalizeMediaStreamUrl(shihabIncoming.shihabStreamUrl).shihabCleanUrl;
  const mehediHdrInfo = shihabRuntimeState.shihabRequestHeadersByUrl.get(
    shihabScopedCacheKey(shihabNormHdrUrl, shihabIsTabIncognito(mehediTabId))
  ) || null;

  const shihabEffectiveRole =
    shihabIncoming.mehediTrackRole ||
    shihabUrlMeta.mehediTrackRole ||
    (String(shihabIncoming.mehediMimeType || "").startsWith("audio/") ? "audio" : "progressive");

  const mehediEffectiveRes =
    shihabIncoming.shihabResolution ||
    shihabUrlMeta.shihabResolution ||
    shihabHeightRatingFromDimensions(shihabIncoming.shihabWidth, shihabIncoming.mehediHeight);

  const mehediIncomingMimeLower = String(shihabIncoming.mehediMimeType || "").toLowerCase();
  const shihabEffectiveExt =
    (mehediIncomingMimeLower.includes("webm") ? "webm" : "") ||
    shihabUrlMeta.shihabExtOverride ||
    (shihabIncoming.shihabExt && SHIHAB_KNOWN_MEDIA_EXTENSIONS.has(String(shihabIncoming.shihabExt).toLowerCase())
      ? String(shihabIncoming.shihabExt).toLowerCase()
      : "") ||
    (mehediIncomingMimeLower.includes("mpegurl") ? "m3u8" : "") ||
    shihabExtractKnownMediaExtension(shihabIncoming.shihabStreamUrl, "") ||
    (shihabEffectiveRole === "audio" ? "m4a" : "mp4");

  const mehediEffectiveSize =
    (shihabIncoming.shihabSizeBytes && shihabIncoming.shihabSizeBytes > 0)
      ? shihabIncoming.shihabSizeBytes
      : (shihabUrlMeta.shihabClenBytes > 0 ? shihabUrlMeta.shihabClenBytes : -1);

  let shihabEffectiveGroup = shihabIncoming.shihabFromManifest
    ? (shihabIncoming.shihabGroupKey || shihabUrlMeta.mehediGroupKey || "")
    : (shihabUrlMeta.mehediGroupKey || shihabIncoming.shihabGroupKey || "");

  const mehediCombinedAltIds = Array.from(new Set([
    ...(Array.isArray(shihabIncoming.mehediAltIds) ? shihabIncoming.mehediAltIds.map(String) : []),
    ...(Array.isArray(shihabUrlMeta.shihabAltIds) ? shihabUrlMeta.shihabAltIds.map(String) : []),
    ...(shihabIncoming.mehediShortcode ? [String(shihabIncoming.mehediShortcode)] : [])
  ].filter(Boolean))).slice(0, 16);

  // Unify live webRequest slices & Facebook/X streams bidirectionally via overlapping groupKey / altIds
  const mehediIncomingAltSet = new Set(mehediCombinedAltIds);
  if (shihabEffectiveGroup) mehediIncomingAltSet.add(shihabEffectiveGroup);

  const shihabCanUnifyIntoExistingManifest =
    Boolean(shihabEffectiveGroup) &&
    (!shihabIncoming.shihabFromManifest || shihabEffectiveGroup.startsWith("twv:") || shihabEffectiveGroup.startsWith("vid:"));
  if (shihabCanUnifyIntoExistingManifest) {
    const mehediMatchingManifestGroups = new Set();
    for (const shihabRec of mehediTabStreams) {
      if (!shihabRec || !shihabRec.shihabGroupKey || shihabRec.shihabGroupKey === shihabEffectiveGroup) continue;
      if (shihabEffectiveGroup.startsWith("twv:") && !shihabRec.shihabGroupKey.startsWith("tw:")) continue;
      if (shihabIncoming.shihabFromManifest && shihabEffectiveGroup.startsWith("vid:") && !shihabRec.shihabGroupKey.startsWith("asset:")) continue;
      if (!shihabRec.shihabFromManifest && !shihabRec.shihabGroupKey.startsWith("asset:")) continue;
      const shihabRecAlts = Array.isArray(shihabRec.mehediAltIds) ? shihabRec.mehediAltIds : [];
      const mehediSharesId =
        shihabRecAlts.includes(shihabEffectiveGroup) ||
        mehediIncomingAltSet.has(shihabRec.shihabGroupKey) ||
        shihabRecAlts.some((a) => (a.startsWith("asset:") || a.startsWith("vid:")) && mehediIncomingAltSet.has(a));
      if (mehediSharesId) {
        mehediMatchingManifestGroups.add(shihabRec.shihabGroupKey);
      }
    }
    if (mehediMatchingManifestGroups.size === 1) {
      shihabEffectiveGroup = mehediMatchingManifestGroups.values().next().value;
      mehediIncomingAltSet.add(shihabEffectiveGroup);
    }
  }

  // Retroactively unify earlier non-manifest webRequest or vid:*/twv:* records when an authoritative manifest arrives second
  // (NEVER merge two distinct asset:A !== asset:B manifest records via a secondary vid:!)
  if (shihabIncoming.shihabFromManifest && shihabEffectiveGroup && mehediIncomingAltSet.size > 0) {
    for (const shihabRec of mehediTabStreams) {
      if (!shihabRec || !shihabRec.shihabGroupKey || shihabRec.shihabGroupKey === shihabEffectiveGroup) continue;
      const shihabIsTwRetro = shihabEffectiveGroup.startsWith("tw:") && shihabRec.shihabGroupKey.startsWith("twv:") && mehediIncomingAltSet.has(shihabRec.shihabGroupKey);
      const shihabCanRetroFbTarget =
        !shihabRec.shihabFromManifest ||
        (shihabRec.shihabGroupKey.startsWith("vid:") && shihabEffectiveGroup.startsWith("asset:"));
      const shihabIsFbRetro =
        shihabCanRetroFbTarget &&
        (shihabEffectiveGroup.startsWith("asset:") || shihabEffectiveGroup.startsWith("vid:")) &&
        (shihabRec.shihabGroupKey.startsWith("asset:") || shihabRec.shihabGroupKey.startsWith("vid:")) &&
        (mehediIncomingAltSet.has(shihabRec.shihabGroupKey) ||
         (Array.isArray(shihabRec.mehediAltIds) && shihabRec.mehediAltIds.some((a) => (a.startsWith("asset:") || a.startsWith("vid:")) && mehediIncomingAltSet.has(a))));
      if (shihabIsTwRetro || shihabIsFbRetro) {
        shihabRec.shihabGroupKey = shihabEffectiveGroup;
        shihabRec.mehediAltIds = Array.from(new Set([...(shihabRec.mehediAltIds || []), ...mehediCombinedAltIds, shihabEffectiveGroup])).slice(0, 16);
      }
    }
  }

  // Inherit or propagate shihabTitleHint strictly within the exact same groupKey
  let mehediEffectiveTitleHint = shihabIncoming.shihabTitleHint || "";
  if (shihabEffectiveGroup) {
    if (mehediEffectiveTitleHint) {
      for (const shihabPeer of mehediTabStreams) {
        if (shihabPeer.shihabGroupKey === shihabEffectiveGroup && !shihabPeer.shihabTitleHint) {
          shihabPeer.shihabTitleHint = mehediEffectiveTitleHint;
        }
      }
    } else {
      const shihabTitledPeer = mehediTabStreams.find(
        (mehediP) => mehediP.shihabGroupKey === shihabEffectiveGroup && Boolean(mehediP.shihabTitleHint)
      );
      if (shihabTitledPeer) {
        mehediEffectiveTitleHint = shihabTitledPeer.shihabTitleHint;
      }
    }
  }

  const shihabSafeIncomingReferer = shihabSanitizeHttpHeaderUrl(shihabIncoming.mehediCapturedReferer);
  const shihabSafeIncomingOrigin = shihabSanitizeHttpHeaderUrl(shihabIncoming.shihabOrigin);
  const shihabSafeHdrReferer = shihabSanitizeHttpHeaderUrl(mehediHdrInfo && mehediHdrInfo.mehediReferer);
  const shihabSafeHdrOrigin = shihabSanitizeHttpHeaderUrl(mehediHdrInfo && mehediHdrInfo.shihabOrigin);

  const mehediExisting = mehediTabStreams.find((shihabRec) => shihabRec.shihabStreamUrl === shihabIncoming.shihabStreamUrl);
  if (mehediExisting) {
    let shihabExistingChanged = false;
    if (typeof shihabIncoming.shihabFrameId === "number") {
      shihabTrackActiveMediaFrame(mehediTabId, shihabIncoming.shihabFrameId);
    }
    if (shihabEffectiveExt === "m3u8" || String(shihabIncoming.mehediMimeType || "").toLowerCase().includes("mpegurl")) {
      if (mehediExisting.shihabExt !== "m3u8") shihabExistingChanged = true;
      mehediExisting.shihabExt = "m3u8";
      mehediExisting.mehediMimeType = "application/vnd.apple.mpegurl";
      mehediExisting.shihabSkipBinaryProbe = true;
    }
    if (mehediEffectiveSize > mehediExisting.shihabSizeBytes) {
      mehediExisting.shihabSizeBytes = mehediEffectiveSize;
      shihabExistingChanged = true;
    }
    if (mehediEffectiveRes && !mehediExisting.shihabResolution) {
      mehediExisting.shihabResolution = mehediEffectiveRes;
      shihabExistingChanged = true;
    }
    if (shihabIncoming.shihabWidth > 0 && !mehediExisting.shihabWidth) {
      mehediExisting.shihabWidth = shihabIncoming.shihabWidth;
      shihabExistingChanged = true;
    }
    if (shihabIncoming.mehediHeight > 0 && !mehediExisting.mehediHeight) {
      mehediExisting.mehediHeight = shihabIncoming.mehediHeight;
      shihabExistingChanged = true;
    }
    if (shihabIncoming.mehediDurationSec > 0 && !mehediExisting.mehediDurationSec) {
      mehediExisting.mehediDurationSec = shihabIncoming.mehediDurationSec;
      shihabExistingChanged = true;
    }
    if (shihabIncoming.mehediTrackRole && mehediExisting.mehediTrackRole === "progressive" && shihabIncoming.mehediTrackRole !== "progressive") {
      mehediExisting.mehediTrackRole = shihabIncoming.mehediTrackRole;
      shihabExistingChanged = true;
    }
    if (shihabEffectiveGroup && (!mehediExisting.shihabGroupKey || (shihabIncoming.shihabFromManifest && mehediExisting.shihabGroupKey !== shihabEffectiveGroup))) {
      mehediExisting.shihabGroupKey = shihabEffectiveGroup;
      shihabExistingChanged = true;
    }
    if (shihabIncoming.shihabFromManifest && !mehediExisting.shihabFromManifest) {
      mehediExisting.shihabFromManifest = true;
      shihabExistingChanged = true;
    }
    if (mehediCombinedAltIds.length > 0) {
      const shihabPrevLen = (mehediExisting.mehediAltIds || []).length;
      const shihabMergedAlt = Array.from(new Set([...(mehediExisting.mehediAltIds || []), ...mehediCombinedAltIds])).slice(0, 16);
      if (shihabMergedAlt.length !== shihabPrevLen) shihabExistingChanged = true;
      mehediExisting.mehediAltIds = shihabMergedAlt;
    }
    if (shihabIncoming.mehediShortcode && !mehediExisting.mehediShortcode) {
      mehediExisting.mehediShortcode = shihabIncoming.mehediShortcode;
      shihabExistingChanged = true;
    }
    if (mehediEffectiveTitleHint && !mehediExisting.shihabTitleHint) {
      mehediExisting.shihabTitleHint = mehediEffectiveTitleHint;
      shihabExistingChanged = true;
    }
    if (shihabIncoming.mehediAudioCompanionUrl && !mehediExisting.mehediAudioCompanionUrl) {
      mehediExisting.mehediAudioCompanionUrl = shihabIncoming.mehediAudioCompanionUrl;
      shihabExistingChanged = true;
    }
    if (Number(shihabIncoming.shihabAudioCompanionBytes || -1) > 0 && mehediExisting.shihabAudioCompanionBytes !== Number(shihabIncoming.shihabAudioCompanionBytes)) {
      mehediExisting.shihabAudioCompanionBytes = Number(shihabIncoming.shihabAudioCompanionBytes);
      shihabExistingChanged = true;
    }
    if (shihabIncoming.mehediCustomUserAgent && mehediExisting.mehediCustomUserAgent !== shihabIncoming.mehediCustomUserAgent) {
      mehediExisting.mehediCustomUserAgent = shihabIncoming.mehediCustomUserAgent;
      shihabExistingChanged = true;
    }
    if (shihabSafeIncomingReferer && !mehediExisting.mehediCapturedReferer) {
      mehediExisting.mehediCapturedReferer = shihabSafeIncomingReferer;
      shihabExistingChanged = true;
    }
    if (shihabSafeIncomingOrigin && !mehediExisting.shihabOrigin) {
      mehediExisting.shihabOrigin = shihabSafeIncomingOrigin;
      shihabExistingChanged = true;
    }
    if (typeof shihabIncoming.shihabFrameId === "number" && (mehediExisting.shihabFrameId === undefined || mehediExisting.shihabFrameId === 0)) {
      mehediExisting.shihabFrameId = shihabIncoming.shihabFrameId;
    }
    if (shihabIncoming.mehediParentMasterUrl && !mehediExisting.mehediParentMasterUrl) {
      mehediExisting.mehediParentMasterUrl = shihabIncoming.mehediParentMasterUrl;
      shihabExistingChanged = true;
    }
    if (typeof shihabIncoming.shihabIsOriginalAudio === "boolean") {
      mehediExisting.shihabIsOriginalAudio = shihabIncoming.shihabIsOriginalAudio;
    }
    if (typeof shihabIncoming.mehediIsHdr === "boolean") {
      mehediExisting.mehediIsHdr = shihabIncoming.mehediIsHdr;
    }
    if (mehediHdrInfo) {
      mehediExisting.shihabOrigin = shihabSafeHdrOrigin || mehediExisting.shihabOrigin;
      mehediExisting.mehediCapturedReferer = shihabSafeHdrReferer || mehediExisting.mehediCapturedReferer;
      mehediExisting.mehediOmitCookies = !mehediHdrInfo.shihabHadCookie;
    }
    // Preserve original shihabDetectedAt (so replayed manifests never corrupt freshness ordering!),
    // and only bump LRU array tail position on live non-replay observations!
    if (!shihabIncoming.shihabIsReplay) {
      const shihabExistingIdx = mehediTabStreams.indexOf(mehediExisting);
      if (shihabExistingIdx >= 0 && shihabExistingIdx < mehediTabStreams.length - 1) {
        mehediTabStreams.splice(shihabExistingIdx, 1);
        mehediTabStreams.push(mehediExisting);
      }
    }
    if (shihabExistingChanged) {
      shihabSchedulePersistTabStreams();
    }
    return mehediExisting;
  }

  const mehediHasCustomMobileUa = Boolean(shihabIncoming.mehediCustomUserAgent);
  const shihabDefaultGvOrigin = (shihabUrlMeta.mehediIsGoogleVideo && !mehediHasCustomMobileUa)
    ? "https://www.youtube.com"
    : "";
  const mehediDefaultGvReferer = "";

  const shihabNewRecord = {
    shihabStreamUrl: shihabIncoming.shihabStreamUrl,
    mehediMimeType: shihabEffectiveExt === "m3u8" ? "application/vnd.apple.mpegurl" : (shihabIncoming.mehediMimeType || ""),
    shihabCodecs: shihabIncoming.shihabCodecs || "",
    shihabExt: shihabEffectiveExt,
    shihabSizeBytes: mehediEffectiveSize,
    shihabExactSizeKnown: Boolean(shihabIncoming.shihabExactSizeKnown || shihabUrlMeta.shihabClenBytes > 0),
    mehediTrackRole: shihabEffectiveRole,
    shihabWidth: shihabIncoming.shihabWidth || 0,
    mehediHeight: shihabIncoming.mehediHeight || 0,
    mehediDurationSec: Number(shihabIncoming.mehediDurationSec || 0),
    shihabResolution: mehediEffectiveRes || "",
    mehediBandwidth: shihabIncoming.mehediBandwidth || 0,
    shihabGroupKey: shihabEffectiveGroup,
    shihabFromManifest: Boolean(shihabIncoming.shihabFromManifest),
    mehediShortcode: shihabIncoming.mehediShortcode || "",
    mehediAltIds: mehediCombinedAltIds,
    shihabTitleHint: mehediEffectiveTitleHint,
    mehediAudioCompanionUrl: shihabIncoming.mehediAudioCompanionUrl || "",
    shihabAudioCompanionBytes: Number(shihabIncoming.shihabAudioCompanionBytes || -1),
    mehediParentMasterUrl: shihabIncoming.mehediParentMasterUrl || "",
    shihabFrameId: typeof shihabIncoming.shihabFrameId === "number" ? shihabIncoming.shihabFrameId : 0,
    mehediCustomUserAgent: shihabIncoming.mehediCustomUserAgent || "",
    shihabIsOriginalAudio: Boolean(shihabIncoming.shihabIsOriginalAudio),
    mehediIsHdr: Boolean(shihabIncoming.mehediIsHdr),
    shihabSkipBinaryProbe: Boolean(shihabIncoming.shihabSkipBinaryProbe),
    mehediIsGoogleVideo: shihabUrlMeta.mehediIsGoogleVideo,
    // Always prefer authentic webRequest Origin/Referer headers over synthetic frame location values (prevents about:srcdoc / "null"!)
    shihabOrigin: shihabSafeHdrOrigin || shihabSafeIncomingOrigin || shihabDefaultGvOrigin,
    mehediCapturedReferer: shihabSafeHdrReferer || shihabSafeIncomingReferer || mehediDefaultGvReferer,
    mehediOmitCookies: typeof shihabIncoming.mehediOmitCookies === "boolean"
      ? shihabIncoming.mehediOmitCookies
      : (mehediHdrInfo ? !mehediHdrInfo.shihabHadCookie : shihabUrlMeta.mehediIsGoogleVideo),
    shihabIsDrm: false,
    shihabDetectedAt: Date.now()
  };

  mehediTabStreams.push(shihabNewRecord);
  if (mehediTabStreams.length > 260) {
    mehediTabStreams.splice(0, mehediTabStreams.length - 260);
  }
  shihabTrackActiveMediaFrame(mehediTabId, shihabNewRecord.shihabFrameId);

  // Enforce global cross-tab stream cap (1500) so long browsing sessions stay tightly memory-bounded
  let shihabGlobalStreamCount = 0;
  for (const shihabLst of shihabRuntimeState.mehediDetectedStreamsByTab.values()) {
    shihabGlobalStreamCount += Array.isArray(shihabLst) ? shihabLst.length : 0;
  }
  if (shihabGlobalStreamCount > SHIHAB_GLOBAL_MAX_STREAMS) {
    let shihabToEvict = shihabGlobalStreamCount - SHIHAB_GLOBAL_MAX_STREAMS;
    for (const [mehediEvictTid, shihabEvictList] of shihabRuntimeState.mehediDetectedStreamsByTab.entries()) {
      if (shihabToEvict <= 0) break;
      if (mehediEvictTid === mehediTabId || !Array.isArray(shihabEvictList) || shihabEvictList.length === 0) continue;
      if (shihabEvictList.length <= shihabToEvict) {
        shihabToEvict -= shihabEvictList.length;
        shihabRuntimeState.mehediDetectedStreamsByTab.delete(mehediEvictTid);
      } else {
        shihabEvictList.splice(0, shihabToEvict);
        shihabToEvict = 0;
      }
    }
  }
  shihabSchedulePersistTabStreams();

  // Defer eager 32 KB CDN probes when resolution & track role are already known from manifest/JSON/URL metadata;
  // otherwise route missing resolution/role probes through the bounded concurrency=2 queue (max 12 queued per tab).
  const shihabHasKnownRole = Boolean(
    shihabIncoming.mehediTrackRole ||
    shihabUrlMeta.mehediTrackRole ||
    String(shihabIncoming.mehediMimeType || "").startsWith("audio/")
  );
  if (!shihabNewRecord.shihabSkipBinaryProbe &&
      shihabNewRecord.shihabExt !== "m3u8" &&
      (!shihabNewRecord.shihabResolution || !shihabHasKnownRole)) {
    shihabEnqueueBinaryHeaderProbe(shihabNewRecord, mehediTabId);
  }
  if (shihabNewRecord.shihabExt === "m3u8" && !shihabNewRecord.shihabResolution && !shihabNewRecord.mehediParentMasterUrl) {
    shihabExpandHlsMasterPlaylistOnce(shihabNewRecord.shihabStreamUrl, mehediTabId, shihabNewRecord);
  }

  return shihabNewRecord;
}

async function mehediFetchLiveTabCaptionAndTitle(shihabTabId, shihabSkipDomQuery) {
  let mehediCaption = "";
  let shihabTabUrl = "";
  let mehediTabTitle = "";
  const shihabNow = Date.now();

  if (typeof shihabTabId === "number" && shihabTabId >= 0) {
    try {
      const shihabTabObj = await chrome.tabs.get(shihabTabId);
      if (shihabTabObj) {
        shihabTabUrl = shihabTabObj.url || "";
        mehediTabTitle = shihabTabObj.title || "";
      }
    } catch (_) {}

    const shihabCachedCap = shihabRuntimeState.shihabCaptionCacheByTab.get(shihabTabId);
    if (
      shihabCachedCap &&
      shihabCachedCap.shihabTabUrl === shihabTabUrl &&
      (shihabNow - shihabCachedCap.shihabCachedAtMs) < 3000 &&
      (shihabSkipDomQuery || shihabCachedCap.shihabQueriedDom)
    ) {
      return shihabCachedCap.mehediResult;
    }

    if (!shihabSkipDomQuery) {
      try {
        const shihabDomReply = await Promise.race([
          chrome.tabs.sendMessage(shihabTabId, { shihabCmd: "mehedi_get_video_caption" }, { frameId: 0 }).catch(() => null),
          new Promise((resolve) => setTimeout(() => resolve(null), 650))
        ]);
        if (shihabDomReply && shihabDomReply.shihabVideoTitle) {
          mehediCaption = shihabDomReply.shihabVideoTitle;
        }
        if (!shihabTabUrl && shihabDomReply && shihabDomReply.mehediPageUrl) {
          shihabTabUrl = shihabDomReply.mehediPageUrl;
        }
      } catch (_) {}
    }
  }

  const shihabBestStem = mehediSanitizeVideoTitleForFile(mehediCaption || mehediTabTitle, shihabTabUrl);
  const mehediResult = {
    shihabBestStem,
    mehediHasRealCaption: Boolean(mehediCaption && mehediCaption.trim().length > 1),
    shihabTabUrl,
    mehediTabTitle
  };
  if (typeof shihabTabId === "number" && shihabTabId >= 0) {
    shihabRuntimeState.shihabCaptionCacheByTab.set(shihabTabId, {
      shihabTabUrl,
      shihabCachedAtMs: shihabNow,
      shihabQueriedDom: !shihabSkipDomQuery,
      mehediResult
    });
    if (shihabRuntimeState.shihabCaptionCacheByTab.size > 80) {
      shihabRuntimeState.shihabCaptionCacheByTab.delete(shihabRuntimeState.shihabCaptionCacheByTab.keys().next().value);
    }
  }
  return mehediResult;
}

// Pair DASH Video-only tracks with their matching Audio track, attach exact resolutions, VIDEO vs AUDIO tags, and sizes
async function mehediEnrichStreamDisplayNamesForTab(shihabTabId, shihabOptions) {
  await shihabSessionHydratePromise;
  const mehediRawStreams = shihabRuntimeState.mehediDetectedStreamsByTab.get(shihabTabId) || [];
  if (mehediRawStreams.length === 0) return [];

  const mehediValidStreams = mehediRawStreams.filter((shihabRec) => !shihabRec.shihabIsDrm);
  if (mehediValidStreams.length === 0) return [];

  const shihabAllHaveTitleHint = mehediValidStreams.every((r) => Boolean(r && r.shihabTitleHint));
  const shihabSkipDomCap = Boolean((shihabOptions && shihabOptions.skipDomCaptionQuery) || shihabAllHaveTitleHint);
  const shihabMeta = await mehediFetchLiveTabCaptionAndTitle(shihabTabId, shihabSkipDomCap);

  // Precompute O(N) lookup structures for audio tracks, distinct groups, and expanded HLS masters
  const shihabAudioTracks = [];
  const shihabAudioTracksByGroup = new Map();
  const shihabDistinctGroups = new Set();
  const shihabResolvedHlsParents = new Set();
  const shihabResolvedHlsGroups = new Set();
  const shihabResolvedHlsAltUrls = new Set();
  const shihabTabExpandedHls = shihabGetExpandedHlsSetForTab(shihabTabId);

  for (let i = 0; i < mehediValidStreams.length; i++) {
    const r = mehediValidStreams[i];
    if (r.shihabGroupKey) shihabDistinctGroups.add(r.shihabGroupKey);
    if (r.mehediTrackRole === "audio") {
      shihabAudioTracks.push(r);
      if (r.shihabGroupKey) {
        let gList = shihabAudioTracksByGroup.get(r.shihabGroupKey);
        if (!gList) {
          gList = [];
          shihabAudioTracksByGroup.set(r.shihabGroupKey, gList);
        }
        gList.push(r);
      }
    }
    if (r.shihabExt === "m3u8" && Boolean(r.shihabResolution)) {
      if (r.mehediParentMasterUrl) shihabResolvedHlsParents.add(r.mehediParentMasterUrl);
      if (r.shihabGroupKey) shihabResolvedHlsGroups.add(r.shihabGroupKey);
      if (Array.isArray(r.mehediAltIds)) {
        for (let j = 0; j < r.mehediAltIds.length; j++) {
          const alt = r.mehediAltIds[j];
          if (shihabTabExpandedHls.has(alt)) shihabResolvedHlsAltUrls.add(alt);
        }
      }
    }
  }

  function mehediSelectBestCompanionAudio(shihabVideoRec) {
    let mehediSameGroupAudios = shihabVideoRec.shihabGroupKey
      ? (shihabAudioTracksByGroup.get(shihabVideoRec.shihabGroupKey) || [])
      : shihabAudioTracks.filter((shihabA) => Math.abs(shihabA.shihabDetectedAt - shihabVideoRec.shihabDetectedAt) < 30000);

    // Fallback across shared altIds (asset:/vid:) so split FB manifest/webRequest audio tracks still pair cleanly!
    if (mehediSameGroupAudios.length === 0 && shihabVideoRec.shihabGroupKey && Array.isArray(shihabVideoRec.mehediAltIds) && shihabVideoRec.mehediAltIds.length > 0) {
      const shihabVidAltSet = new Set(shihabVideoRec.mehediAltIds.filter((a) => a && (a.startsWith("asset:") || a.startsWith("vid:"))));
      shihabVidAltSet.add(shihabVideoRec.shihabGroupKey);
      mehediSameGroupAudios = shihabAudioTracks.filter((shihabA) =>
        shihabA && (
          shihabVidAltSet.has(shihabA.shihabGroupKey) ||
          (Array.isArray(shihabA.mehediAltIds) && shihabA.mehediAltIds.some((a) => shihabVidAltSet.has(a)))
        )
      );
    }

    const shihabPool = mehediSameGroupAudios.length > 0
      ? mehediSameGroupAudios
      : (!shihabVideoRec.shihabGroupKey ? shihabAudioTracks : []);
    if (shihabPool.length === 0) return null;

    const mehediVidExt = String(shihabVideoRec.shihabExt || "mp4").toLowerCase();
    const shihabSortedAudios = shihabPool.slice().sort((mehediA, shihabB) => {
      const shihabAOrig = mehediA.shihabIsOriginalAudio ? 1 : 0;
      const mehediBOrig = shihabB.shihabIsOriginalAudio ? 1 : 0;
      if (shihabAOrig !== mehediBOrig) return mehediBOrig - shihabAOrig;

      const mehediACompat = mehediVidExt === "webm"
        ? (mehediA.shihabExt === "webm" ? 1 : 0)
        : (mehediA.shihabExt === "m4a" || mehediA.shihabExt === "mp4" ? 1 : 0);
      const shihabBCompat = mehediVidExt === "webm"
        ? (shihabB.shihabExt === "webm" ? 1 : 0)
        : (shihabB.shihabExt === "m4a" || shihabB.shihabExt === "mp4" ? 1 : 0);
      if (mehediACompat !== shihabBCompat) return shihabBCompat - mehediACompat;
      return (shihabB.mehediBandwidth || shihabB.shihabSizeBytes || 0) - (mehediA.mehediBandwidth || mehediA.shihabSizeBytes || 0);
    });
    return shihabSortedAudios[0];
  }

  const mehediHasMultipleGroups = shihabDistinctGroups.size > 1;
  const shihabFallbackSiteStem = mehediHasMultipleGroups
    ? mehediSanitizeVideoTitleForFile("", shihabMeta.shihabTabUrl)
    : "";

  const mehediPrepared = [];
  for (const shihabEntry of mehediValidStreams) {
    // O(1) master HLS hiding check via precomputed Sets
    if (shihabEntry.shihabExt === "m3u8" && !shihabEntry.shihabResolution && !shihabEntry.mehediParentMasterUrl) {
      const mehediHasOwnVariants =
        shihabResolvedHlsParents.has(shihabEntry.shihabStreamUrl) ||
        (Boolean(shihabEntry.shihabGroupKey) && shihabResolvedHlsGroups.has(shihabEntry.shihabGroupKey)) ||
        shihabResolvedHlsAltUrls.has(shihabEntry.shihabStreamUrl);
      if (mehediHasOwnVariants) continue;
    }

    const mehediIsAudioOnly = shihabEntry.mehediTrackRole === "audio";
    let shihabCompanionUrl = shihabEntry.mehediAudioCompanionUrl || "";
    let mehediCompanionBytes = shihabEntry.shihabAudioCompanionBytes > 0 ? shihabEntry.shihabAudioCompanionBytes : -1;

    if (shihabEntry.mehediTrackRole === "video_only") {
      if (!shihabCompanionUrl) {
        const mehediBestAudio = mehediSelectBestCompanionAudio(shihabEntry);
        if (mehediBestAudio) {
          shihabCompanionUrl = mehediBestAudio.shihabStreamUrl;
          mehediCompanionBytes = mehediBestAudio.shihabSizeBytes > 0 ? mehediBestAudio.shihabSizeBytes : -1;
        }
      }
    }

    const shihabDisplayBytes = (!mehediIsAudioOnly && shihabEntry.shihabSizeBytes > 0)
      ? (shihabEntry.shihabSizeBytes + (mehediCompanionBytes > 0 ? mehediCompanionBytes : 0))
      : shihabEntry.shihabSizeBytes;

    const mehediFmtUpper = (shihabEntry.shihabExt === "m3u8" ? "MP4" : (shihabEntry.shihabExt || "mp4")).toUpperCase();
    const shihabMediaKind = mehediIsAudioOnly ? "AUDIO" : "VIDEO";
    const mehediQualText = mehediIsAudioOnly
      ? (shihabEntry.shihabResolution || "Audio")
      : (shihabEntry.shihabResolution || (shihabEntry.shihabExt === "m3u8" ? "HLS" : "HD"));
    const shihabBadgeText = `${mehediFmtUpper} ${mehediQualText}`;

    let mehediRawUrlLeaf = shihabEntry.shihabStreamUrl.split("?")[0].split("/").pop() || "";
    try {
      mehediRawUrlLeaf = decodeURIComponent(mehediRawUrlLeaf);
    } catch (_) {}
    let shihabCleanStem = "";
    if (!shihabIsGibberishOrCdnFileName(mehediRawUrlLeaf) && mehediRawUrlLeaf.includes(".")) {
      shihabCleanStem = mehediRawUrlLeaf.replace(/\.[a-z0-9]{2,5}$/i, "");
    } else if (shihabEntry.shihabTitleHint) {
      shihabCleanStem = mehediSanitizeVideoTitleForFile(shihabEntry.shihabTitleHint, shihabMeta.shihabTabUrl);
    } else if (!mehediHasMultipleGroups) {
      shihabCleanStem = shihabMeta.shihabBestStem;
    } else {
      const mehediShortGrp = String(shihabEntry.mehediShortcode || shihabEntry.shihabGroupKey || "").replace(/^[a-z]+:/i, "").slice(-8);
      shihabCleanStem = mehediShortGrp
        ? `${shihabFallbackSiteStem} ${mehediShortGrp}`
        : shihabFallbackSiteStem;
    }

    const mehediTargetExt = shihabEntry.shihabExt === "m3u8"
      ? ".mp4"
      : ("." + (shihabEntry.shihabExt || (mehediIsAudioOnly ? "m4a" : "mp4")));
    const shihabQualTagForFile = mehediIsAudioOnly ? "Audio" : (shihabEntry.shihabResolution || "");
    const mehediResolvedName = shihabQualTagForFile
      ? `${shihabCleanStem} [${shihabQualTagForFile}]${mehediTargetExt}`
      : `${shihabCleanStem}${mehediTargetExt}`;

    mehediPrepared.push({
      shihabStreamUrl: shihabEntry.shihabStreamUrl,
      mehediMimeType: shihabEntry.mehediMimeType,
      shihabExt: shihabEntry.shihabExt,
      shihabSizeBytes: shihabEntry.shihabSizeBytes,
      mehediDisplaySizeBytes: shihabDisplayBytes,
      mehediMediaKind: shihabMediaKind,
      mehediTrackRole: shihabEntry.mehediTrackRole,
      shihabWidth: shihabEntry.shihabWidth || 0,
      mehediHeight: shihabEntry.mehediHeight || 0,
      mehediDurationSec: shihabEntry.mehediDurationSec || 0,
      shihabResolution: shihabEntry.shihabResolution || "",
      shihabQualityLabel: shihabQualTagForFile,
      mehediBadge: shihabBadgeText,
      shihabDisplayName: shihabCleanStem,
      shihabTitleHint: shihabEntry.shihabTitleHint || "",
      mehediResolvedFileName: mehediResolvedName,
      shihabGroupKey: shihabEntry.shihabGroupKey || "",
      mehediShortcode: shihabEntry.mehediShortcode || "",
      mehediAltIds: Array.isArray(shihabEntry.mehediAltIds) ? shihabEntry.mehediAltIds : [],
      mehediAudioCompanionUrl: shihabCompanionUrl,
      shihabAudioCompanionBytes: mehediCompanionBytes,
      mehediParentMasterUrl: shihabEntry.mehediParentMasterUrl || "",
      shihabFrameId: typeof shihabEntry.shihabFrameId === "number" ? shihabEntry.shihabFrameId : 0,
      shihabOrigin: shihabEntry.shihabOrigin || "",
      mehediCapturedReferer: shihabEntry.mehediCapturedReferer || "",
      mehediOmitCookies: Boolean(shihabEntry.mehediOmitCookies),
      mehediCustomUserAgent: shihabEntry.mehediCustomUserAgent || "",
      shihabIsOriginalAudio: Boolean(shihabEntry.shihabIsOriginalAudio),
      mehediIsHdr: Boolean(shihabEntry.mehediIsHdr),
      shihabIsAudioOnly: mehediIsAudioOnly,
      mehediBandwidth: shihabEntry.mehediBandwidth || 0,
      shihabCodecs: shihabEntry.shihabCodecs || "",
      shihabDetectedAt: shihabEntry.shihabDetectedAt
    });
  }

  // Deduplicate same (groupKey + mediaKind + resolution + format) keeping SDR / progressive / MP4 avc1 / largest size first
  mehediPrepared.sort((shihabA, mehediB) => {
    if (shihabA.shihabIsAudioOnly !== mehediB.shihabIsAudioOnly) {
      return shihabA.shihabIsAudioOnly ? 1 : -1;
    }
    if (shihabA.shihabIsAudioOnly && shihabA.shihabIsOriginalAudio !== mehediB.shihabIsOriginalAudio) {
      return shihabA.shihabIsOriginalAudio ? -1 : 1;
    }
    const shihabRankA = mehediNumericHeightRank(shihabA.shihabResolution);
    const mehediRankB = mehediNumericHeightRank(mehediB.shihabResolution);
    if (shihabRankA !== mehediRankB) {
      return mehediRankB - shihabRankA;
    }
    if (shihabA.mehediIsHdr !== mehediB.mehediIsHdr) {
      return shihabA.mehediIsHdr ? 1 : -1;
    }
    const shihabProgA = (shihabA.mehediTrackRole === "progressive" || shihabA.mehediAudioCompanionUrl) ? 1 : 0;
    const mehediProgB = (mehediB.mehediTrackRole === "progressive" || mehediB.mehediAudioCompanionUrl) ? 1 : 0;
    if (shihabProgA !== mehediProgB) {
      return mehediProgB - shihabProgA;
    }
    const shihabMp4A = shihabA.shihabExt === "mp4" || shihabA.shihabExt === "m4a" ? 1 : 0;
    const mehediMp4B = mehediB.shihabExt === "mp4" || mehediB.shihabExt === "m4a" ? 1 : 0;
    if (shihabMp4A !== mehediMp4B) {
      return mehediMp4B - shihabMp4A;
    }
    const shihabAvcA = String(shihabA.shihabCodecs || "").includes("avc1") ? 1 : 0;
    const mehediAvcB = String(mehediB.shihabCodecs || "").includes("avc1") ? 1 : 0;
    if (shihabAvcA !== mehediAvcB) {
      return mehediAvcB - shihabAvcA;
    }
    return (mehediB.mehediDisplaySizeBytes || mehediB.mehediBandwidth || 0) -
           (shihabA.mehediDisplaySizeBytes || shihabA.mehediBandwidth || 0);
  });

  const shihabGroupsWithPlayableSound = new Set();
  for (let i = 0; i < mehediPrepared.length; i++) {
    const shihabCand = mehediPrepared[i];
    if (
      !shihabCand.shihabIsAudioOnly &&
      shihabCand.shihabGroupKey &&
      (shihabCand.mehediTrackRole === "progressive" || Boolean(shihabCand.mehediAudioCompanionUrl))
    ) {
      shihabGroupsWithPlayableSound.add(shihabCand.shihabGroupKey);
    }
  }

  const shihabDeduped = [];
  const mehediSeenVariantKeys = new Set();
  for (const shihabItem of mehediPrepared) {
    // O(1) check: skip video_only streams that have NO audio companion WHEN a progressive or audio-paired stream exists in the SAME non-empty group
    if (
      shihabItem.mehediTrackRole === "video_only" &&
      !shihabItem.mehediAudioCompanionUrl &&
      shihabItem.shihabGroupKey &&
      shihabGroupsWithPlayableSound.has(shihabItem.shihabGroupKey)
    ) {
      continue;
    }

    const mehediDedupKey = shihabItem.shihabIsAudioOnly
      ? `${shihabItem.shihabGroupKey || shihabItem.shihabStreamUrl}|AUDIO`
      : (shihabItem.shihabGroupKey && shihabItem.shihabResolution
          ? `${shihabItem.shihabGroupKey}|VIDEO|${shihabItem.shihabResolution}`
          : `${shihabItem.shihabStreamUrl}`);
    if (mehediSeenVariantKeys.has(mehediDedupKey)) {
      continue;
    }
    mehediSeenVariantKeys.add(mehediDedupKey);
    shihabDeduped.push(shihabItem);
  }

  return shihabDeduped;
}

const shihabPushTimersByTab = new Map();
const shihabLastPushedSigByTab = new Map();
const shihabPushGenByTab = new Map();

function shihabBumpTabPushGen(mehediTabId) {
  const shihabNextGen = (shihabPushGenByTab.get(mehediTabId) || 0) + 1;
  shihabPushGenByTab.set(mehediTabId, shihabNextGen);
  return shihabNextGen;
}

function shihabClearTabPushState(mehediTabId, shihabDeleteGen) {
  const shihabTmr = shihabPushTimersByTab.get(mehediTabId);
  if (shihabTmr) {
    clearTimeout(shihabTmr);
    shihabPushTimersByTab.delete(mehediTabId);
  }
  shihabLastPushedSigByTab.delete(mehediTabId);
  if (shihabDeleteGen) {
    shihabPushGenByTab.delete(mehediTabId);
  } else {
    shihabBumpTabPushGen(mehediTabId);
  }
}

function shihabPushUpdatedStreamsToTab(mehediTabId, shihabForcePush) {
  if (typeof mehediTabId !== "number" || mehediTabId < 0) return;
  mehediUpdateToolbarBadgeForTab(mehediTabId);

  const mehediRunPush = () => {
    shihabPushTimersByTab.delete(mehediTabId);
    const shihabMyGen = shihabBumpTabPushGen(mehediTabId);
    mehediEnrichStreamDisplayNamesForTab(mehediTabId, { skipDomCaptionQuery: true }).then((shihabEnriched) => {
      if (shihabPushGenByTab.get(mehediTabId) !== shihabMyGen) {
        return;
      }
      const shihabShowFlag = shihabRuntimeState.mehediShowVideoPanel !== false;
      const shihabMiniFlag = Boolean(shihabRuntimeState.shihabPanelMiniMode);
      const mehediPrevKey = shihabRuntimeState.shihabPreventKey || "Alt";
      const shihabForceKey = shihabRuntimeState.mehediForceKey || "Ins";
      const mehediSig = `${shihabShowFlag ? 1 : 0}|${shihabMiniFlag ? 1 : 0}|${mehediPrevKey}|${shihabForceKey}|` +
        (shihabEnriched || []).map((r) =>
          `${r.shihabStreamUrl}:${r.shihabExt}:${r.mehediTrackRole}:${r.shihabResolution}:${r.shihabWidth}x${r.mehediHeight}:${r.mehediDurationSec}:${r.mehediDisplaySizeBytes}:${r.shihabGroupKey}:${r.mehediAudioCompanionUrl}:${r.shihabTitleHint}:${(r.mehediAltIds || []).length}`
        ).join(",");
      if (!shihabForcePush && shihabLastPushedSigByTab.get(mehediTabId) === mehediSig) {
        return;
      }
      const shihabPayload = {
        shihabCmd: "mehedi_streams_updated",
        shihabShowPanel: shihabShowFlag,
        shihabPanelMiniMode: shihabMiniFlag,
        mehediPreventKey: mehediPrevKey,
        shihabForceKey: shihabForceKey,
        mehediStreams: shihabEnriched
      };
      // Target ONLY active media frameIds (+ frame 0) instead of broadcasting across dozens of unrelated ad iframes
      const shihabTargetFrames = new Set(shihabRuntimeState.shihabActiveMediaFrameIdsByTab.get(mehediTabId) || []);
      shihabTargetFrames.add(0);
      const shihabSendPromises = [];
      for (const shihabFid of shihabTargetFrames) {
        shihabSendPromises.push(
          chrome.tabs.sendMessage(mehediTabId, shihabPayload, { frameId: shihabFid })
            .then(() => true)
            .catch(() => false)
        );
      }
      Promise.all(shihabSendPromises).then((shihabResults) => {
        if (shihabPushGenByTab.get(mehediTabId) !== shihabMyGen) return;
        if (shihabResults.some(Boolean)) {
          shihabLastPushedSigByTab.set(mehediTabId, mehediSig);
        } else {
          shihabLastPushedSigByTab.delete(mehediTabId);
        }
      }).catch(() => {
        if (shihabPushGenByTab.get(mehediTabId) === shihabMyGen) {
          shihabLastPushedSigByTab.delete(mehediTabId);
        }
      });
    }).catch(() => {});
  };

  if (shihabForcePush) {
    const shihabPrevTmr = shihabPushTimersByTab.get(mehediTabId);
    if (shihabPrevTmr) {
      clearTimeout(shihabPrevTmr);
      shihabPushTimersByTab.delete(mehediTabId);
    }
    mehediRunPush();
    return;
  }

  if (shihabPushTimersByTab.has(mehediTabId)) {
    return;
  }
  shihabPushTimersByTab.set(mehediTabId, setTimeout(mehediRunPush, 120));
}

function shihabSendNativeMessageWithTimeout(shihabPayload, mehediTimeoutMs) {
  const shihabLimit = Math.max(500, Number(mehediTimeoutMs || 2500));
  return new Promise((shihabResolve) => {
    let shihabSettled = false;
    const shihabTimer = setTimeout(() => {
      if (!shihabSettled) {
        shihabSettled = true;
        shihabResolve(null);
      }
    }, shihabLimit);
    try {
      const mehediCall = chrome.runtime.sendNativeMessage(MEHEDI_NATIVE_HOST_NAME, shihabPayload);
      if (mehediCall && typeof mehediCall.then === "function") {
        mehediCall.then((shihabReply) => {
          if (!shihabSettled) {
            shihabSettled = true;
            clearTimeout(shihabTimer);
            shihabResolve(shihabReply || null);
          }
        }).catch(() => {
          if (!shihabSettled) {
            shihabSettled = true;
            clearTimeout(shihabTimer);
            shihabResolve(null);
          }
        });
      } else {
        if (!shihabSettled) {
          shihabSettled = true;
          clearTimeout(shihabTimer);
          shihabResolve(null);
        }
      }
    } catch (_) {
      if (!shihabSettled) {
        shihabSettled = true;
        clearTimeout(shihabTimer);
        shihabResolve(null);
      }
    }
  });
}

async function shihabHydrateBridgeTokenFromSession() {
  if (shihabRuntimeState.shihabBridgeAuthToken) {
    return shihabRuntimeState.shihabBridgeAuthToken;
  }
  if (chrome.storage && chrome.storage.session) {
    try {
      const shihabSess = await chrome.storage.session.get([SHIHAB_SESSION_BRIDGE_TOKEN_KEY]);
      const shihabStoredTok = shihabSess && typeof shihabSess[SHIHAB_SESSION_BRIDGE_TOKEN_KEY] === "string"
        ? shihabSess[SHIHAB_SESSION_BRIDGE_TOKEN_KEY].trim()
        : "";
      if (shihabStoredTok) {
        shihabRuntimeState.shihabBridgeAuthToken = shihabStoredTok;
        return shihabStoredTok;
      }
    } catch (_) {}
  }
  return shihabRuntimeState.shihabBridgeAuthToken || "";
}

async function mehediEnsureBridgeToken(shihabForceRefresh) {
  if (!shihabForceRefresh && shihabRuntimeState.shihabBridgeAuthToken) {
    return shihabRuntimeState.shihabBridgeAuthToken;
  }
  if (!shihabForceRefresh && shihabRuntimeState.shihabBridgeTokenPromise) {
    return shihabRuntimeState.shihabBridgeTokenPromise;
  }
  const mehediPromise = (async () => {
    if (!shihabForceRefresh) {
      const shihabHydrated = await shihabHydrateBridgeTokenFromSession();
      if (shihabHydrated) {
        return shihabHydrated;
      }
    }
    try {
      const shihabReply = await shihabSendNativeMessageWithTimeout({ action: "get-bridge-token" }, 2200);
      if (shihabReply && shihabReply.ok && typeof shihabReply.token === "string" && shihabReply.token.trim()) {
        const shihabCleanToken = shihabReply.token.trim();
        shihabRuntimeState.shihabBridgeAuthToken = shihabCleanToken;
        if (chrome.storage && chrome.storage.session) {
          chrome.storage.session.set({ [SHIHAB_SESSION_BRIDGE_TOKEN_KEY]: shihabCleanToken }).catch(() => {});
        }
        return shihabCleanToken;
      }
    } catch (_) {}
    return shihabForceRefresh ? "" : (shihabRuntimeState.shihabBridgeAuthToken || "");
  })();
  shihabRuntimeState.shihabBridgeTokenPromise = mehediPromise;
  try {
    return await mehediPromise;
  } finally {
    if (shihabRuntimeState.shihabBridgeTokenPromise === mehediPromise) {
      shihabRuntimeState.shihabBridgeTokenPromise = null;
    }
  }
}

function shihabBuildBridgeRequestHeaders(mehediBaseHeaders, mehediToken) {
  const shihabHdrs = Object.assign({ "X-Shihab-Client": "MV3-Extension" }, mehediBaseHeaders || {});
  if (mehediToken) {
    shihabHdrs["X-MHS-Bridge-Token"] = mehediToken;
  }
  return shihabHdrs;
}

async function mehediAuthenticatedBridgeFetch(shihabPathAndQuery, mehediFetchOptions, mehediTimeoutMs) {
  const shihabHttpTimeout = Math.max(800, Number(mehediTimeoutMs || 1800));
  const shihabIsPing = shihabPathAndQuery === "/shihab/ping" || String(shihabPathAndQuery).startsWith("/shihab/ping?");
  const mehediRunFetchOnce = async (shihabToken) => {
    const mehediController = new AbortController();
    const shihabTimer = setTimeout(() => mehediController.abort(), shihabHttpTimeout);
    try {
      const shihabOpts = Object.assign({}, mehediFetchOptions || {});
      shihabOpts.headers = shihabBuildBridgeRequestHeaders(mehediFetchOptions ? mehediFetchOptions.headers : null, shihabToken);
      shihabOpts.signal = mehediController.signal;
      return await fetch(SHIHAB_BRIDGE_BASE_URL + shihabPathAndQuery, shihabOpts);
    } finally {
      clearTimeout(shihabTimer);
    }
  };

  // Recover token from session storage after MV3 SW wake; for non-ping endpoints proactively ensure token before attempt 1.
  let shihabToken = shihabRuntimeState.shihabBridgeAuthToken || "";
  if (!shihabToken) {
    shihabToken = await shihabHydrateBridgeTokenFromSession();
    if (!shihabToken && !shihabIsPing) {
      shihabToken = await mehediEnsureBridgeToken(false);
    }
  }

  let mehediResp = await mehediRunFetchOnce(shihabToken);
  if (mehediResp.status === 401 || mehediResp.status === 403) {
    const shihabFreshToken = await mehediEnsureBridgeToken(true);
    if (shihabFreshToken) {
      mehediResp = await mehediRunFetchOnce(shihabFreshToken);
    }
    if (mehediResp.ok) {
      shihabRuntimeState.shihabBridgeAuthFailed = false;
    } else {
      shihabRuntimeState.shihabBridgeAuthFailed = (mehediResp.status === 401 || mehediResp.status === 403);
    }
  } else if (mehediResp.ok && !shihabIsPing) {
    shihabRuntimeState.shihabBridgeAuthFailed = false;
  }
  return mehediResp;
}

function shihabBuildSafeBatchPayload(mehediRawPayload) {
  const shihabPayload = Object.assign({}, mehediRawPayload || {});
  const mehediLinks = Array.isArray(shihabPayload.links) ? shihabPayload.links : [];
  shihabPayload.links = mehediLinks;
  try {
    const shihabFullJson = JSON.stringify(shihabPayload);
    if (SHIHAB_UTF8_ENCODER.encode(shihabFullJson).byteLength <= SHIHAB_MAX_BATCH_PAYLOAD_BYTES) {
      return shihabPayload;
    }
    const shihabBasePayload = Object.assign({}, shihabPayload, { links: [] });
    const shihabBaseBytes = SHIHAB_UTF8_ENCODER.encode(JSON.stringify(shihabBasePayload)).byteLength;
    const shihabBudget = Math.max(0, SHIHAB_MAX_BATCH_PAYLOAD_BYTES - shihabBaseBytes - 1024);
    const shihabTrimmedLinks = [];
    let mehediUsedBytes = 0;
    for (let i = 0; i < mehediLinks.length; i++) {
      const shihabItem = mehediLinks[i];
      const shihabItemBytes = SHIHAB_UTF8_ENCODER.encode(JSON.stringify(shihabItem)).byteLength + 1;
      if (mehediUsedBytes + shihabItemBytes > shihabBudget) {
        break;
      }
      shihabTrimmedLinks.push(shihabItem);
      mehediUsedBytes += shihabItemBytes;
    }
    shihabPayload.links = shihabTrimmedLinks;
  } catch (_) {}
  return shihabPayload;
}

async function mehediCallDesktopBridge(shihabEndpoint, mehediMethod, shihabPayloadObj, mehediTimeoutMs) {
  try {
    const mehediFetchOpts = {
      method: mehediMethod || "GET",
      headers: { "Content-Type": "application/json" }
    };
    if (shihabPayloadObj && mehediMethod === "POST") {
      mehediFetchOpts.body = JSON.stringify(shihabPayloadObj);
    }
    const shihabResp = await mehediAuthenticatedBridgeFetch(shihabEndpoint, mehediFetchOpts, mehediTimeoutMs || 1800);
    if (shihabResp.ok) {
      return await shihabResp.json();
    }
    if (shihabResp.status !== 401 && shihabResp.status !== 403) {
      if (
        shihabResp.status === 400 ||
        shihabResp.status === 413 ||
        shihabResp.status === 422 ||
        shihabResp.status === 500
      ) {
        try {
          const shihabErrJson = await shihabResp.json();
          if (shihabErrJson && typeof shihabErrJson === "object") {
            return shihabErrJson;
          }
        } catch (_) {}
      }
      return null;
    }
  } catch (shihabHttpErr) {
    // Fall through to Native Messaging host only for explicit user actions (never passive pings/relay polls)
  }

  if (shihabEndpoint === "/shihab/relay-jobs" || String(shihabEndpoint).startsWith("/shihab/relay-") || shihabEndpoint === "/shihab/ping") {
    return null;
  }
  if (
    shihabEndpoint === "/shihab/capture" ||
    shihabEndpoint === "/shihab/capture-batch" ||
    shihabEndpoint === "/shihab/show" ||
    shihabEndpoint === "/shihab/open-updater" ||
    shihabEndpoint === "/shihab/toggle" ||
    shihabEndpoint === "/shihab/start-queue"
  ) {
    try {
      let mehediNativeReq = null;
      if (shihabEndpoint === "/shihab/capture") {
        mehediNativeReq = { action: "capture", capture: shihabPayloadObj };
      } else if (shihabEndpoint === "/shihab/capture-batch") {
        mehediNativeReq = { action: "capture-batch", batch: shihabPayloadObj };
      } else if (shihabEndpoint === "/shihab/open-updater") {
        mehediNativeReq = { action: "open-updater" };
      } else if (shihabEndpoint === "/shihab/toggle") {
        mehediNativeReq = { action: "toggle" };
      } else if (shihabEndpoint === "/shihab/start-queue") {
        mehediNativeReq = { action: "start-queue" };
      } else {
        mehediNativeReq = { action: "show" };
      }
      const shihabNativeReply = await shihabSendNativeMessageWithTimeout(mehediNativeReq, 4800);
      if (shihabNativeReply && shihabNativeReply.ok) {
        shihabRuntimeState.shihabBridgeAuthFailed = false;
        shihabRuntimeState.mehediDesktopOnline = true;
        return shihabNativeReply;
      }
      if (
        shihabNativeReply &&
        typeof shihabNativeReply === "object" &&
        shihabNativeReply.ok === false &&
        !String(shihabNativeReply.message || shihabNativeReply.error || "").startsWith("NativeHost error:")
      ) {
        return shihabNativeReply;
      }
    } catch (_) {}
  }
  return null;
}

let shihabConfigSyncInFlight = null;

const SHIHAB_CAPTURE_OPENED_DNR_RULE_ID = 45779;

async function shihabSyncDeclarativeCaptureOpenedFilesRule() {
  if (!chrome.declarativeNetRequest || typeof chrome.declarativeNetRequest.updateDynamicRules !== "function") {
    return;
  }
  try {
    const mehediShouldEnable = Boolean(
      shihabRuntimeState.mehediDesktopOnline &&
      shihabRuntimeState.shihabIntegrationEnabled &&
      shihabRuntimeState.shihabCaptureOpenedFiles
    );
    if (shihabRuntimeState.shihabLastAppliedDnrEnabled === mehediShouldEnable) {
      return;
    }
    const shihabAddRules = mehediShouldEnable
      ? [{
          id: SHIHAB_CAPTURE_OPENED_DNR_RULE_ID,
          priority: 1,
          action: {
            type: "modifyHeaders",
            responseHeaders: [
              { header: "Content-Disposition", operation: "set", value: "attachment" }
            ]
          },
          condition: {
            regexFilter: "^https?://[^?#]+\\.(pdf|mp3|m4a|wav|ogg|flac|mp4|mkv|webm|mov|avi)(\\?.*)?$",
            resourceTypes: ["main_frame"]
          }
        }]
      : [];
    await chrome.declarativeNetRequest.updateDynamicRules({
      removeRuleIds: [SHIHAB_CAPTURE_OPENED_DNR_RULE_ID],
      addRules: shihabAddRules
    });
    shihabRuntimeState.shihabLastAppliedDnrEnabled = mehediShouldEnable;
  } catch (_) {}
}

async function shihabSyncDesktopConfiguration(mehediAllowRecentCache) {
  if (mehediAllowRecentCache && shihabRuntimeState.mehediDesktopOnline && (Date.now() - shihabRuntimeState.shihabLastConfigSyncMs) < 2500) {
    return {
      ok: true,
      integrationEnabled: shihabRuntimeState.shihabIntegrationEnabled,
      version: shihabRuntimeState.shihabLastBridgeVersion || "",
      panelMiniMode: Boolean(shihabRuntimeState.shihabPanelMiniMode),
      preventKey: shihabRuntimeState.shihabPreventKey || "Alt",
      forceKey: shihabRuntimeState.mehediForceKey || "Ins"
    };
  }
  if (shihabConfigSyncInFlight) {
    return shihabConfigSyncInFlight;
  }
  const shihabSyncPromise = (async () => {
    const mehediReply = await mehediCallDesktopBridge("/shihab/ping", "GET", null, 1500);
    if (mehediReply && mehediReply.ok) {
      shihabRelayConsecutiveFailures = 0;
      shihabRuntimeState.mehediDesktopOnline = true;
      shihabRuntimeState.shihabLastConfigSyncMs = Date.now();
      shihabRuntimeState.shihabLastBridgeVersion = mehediReply.version || shihabRuntimeState.shihabLastBridgeVersion || "";
      shihabRuntimeState.shihabIntegrationEnabled = mehediReply.integrationEnabled !== false;
      shihabRuntimeState.mehediShowVideoPanel = mehediReply.showVideoPanel !== false;
      shihabRuntimeState.shihabPanelMiniMode = Boolean(mehediReply.panelMiniMode);
      shihabRuntimeState.mehediPanelSkipAutoStart = Boolean(mehediReply.panelSkipAutoStart);
      shihabRuntimeState.shihabPreventKey = mehediReply.preventKey || "Alt";
      shihabRuntimeState.mehediForceKey = mehediReply.forceKey || "Ins";
      shihabRuntimeState.shihabMinVideoSizeKb =
        mehediReply.minVideoSizeKb !== undefined && mehediReply.minVideoSizeKb !== null && mehediReply.minVideoSizeKb !== "" && Number.isFinite(Number(mehediReply.minVideoSizeKb))
          ? Math.max(0, Number(mehediReply.minVideoSizeKb))
          : 250;
      shihabRuntimeState.shihabCaptureOpenedFiles = Boolean(mehediReply.captureOpenedFiles);
      shihabRuntimeState.mehediCaptureMinSizeKb =
        mehediReply.captureMinSizeKb !== undefined && mehediReply.captureMinSizeKb !== null && mehediReply.captureMinSizeKb !== "" && Number.isFinite(Number(mehediReply.captureMinSizeKb))
          ? Math.max(0, Number(mehediReply.captureMinSizeKb))
          : 0;
      if (typeof mehediReply.contextMenuItems === "string" && mehediReply.contextMenuItems !== shihabRuntimeState.shihabContextMenuItemsCsv) {
        shihabRuntimeState.shihabContextMenuItemsCsv = mehediReply.contextMenuItems;
        mehediInstallContextMenus(mehediReply.contextMenuItems);
      }
      shihabApplyExtensionSpec(mehediReply.autoCaptureExtensions);
      const shihabMergedExcluded = new Set(String(mehediReply.excludedSites || "").split(/\s+/).filter(Boolean));
      for (const mehediLocalSite of shihabRuntimeState.shihabLocalExcludedSites) {
        if (mehediLocalSite) shihabMergedExcluded.add(mehediLocalSite);
      }
      shihabRuntimeState.shihabExcludedPatterns = Array.from(shihabMergedExcluded);
      shihabRuntimeState.mehediExcludedAddressPatterns = String(mehediReply.excludedAddresses || "").split(/\s+/).filter(Boolean);
      shihabRefreshCompiledExclusionRegexes();
      if (shihabRuntimeState.shihabLastStoredShowVideoPanel !== shihabRuntimeState.mehediShowVideoPanel) {
        shihabRuntimeState.shihabLastStoredShowVideoPanel = shihabRuntimeState.mehediShowVideoPanel;
        chrome.storage.local.set({ mehediShowVideoPanelPref: shihabRuntimeState.mehediShowVideoPanel }).catch(() => {});
      }
      if (!shihabRuntimeState.shihabBridgeAuthToken) {
        mehediEnsureBridgeToken(false).catch(() => {});
      }
      if (mehediReply.updateAvailable && mehediReply.latestVersion) {
        const bridgeLatestNorm = shihabNormalizeVersion(mehediReply.latestVersion);
        if (shihabCompareVersions(bridgeLatestNorm, shihabRuntimeState.shihabUpdateState.latestVersion) > 0) {
          shihabRuntimeState.shihabUpdateState.latestVersion = bridgeLatestNorm;
          if (mehediReply.latestHtmlUrl && SHIHAB_PINNED_RELEASE_URL_RX.test(mehediReply.latestHtmlUrl)) {
            shihabRuntimeState.shihabUpdateState.latestHtmlUrl = mehediReply.latestHtmlUrl;
          }
          shihabPersistStoredUpdateState();
          shihabNotifyActiveTabAboutUpdate(shihabComputeEffectiveUpdateNotice(mehediReply)).catch(() => {});
        }
      }
      if (Number(mehediReply.pendingRelayCount || 0) > 0) {
        shihabKickRelayPollerSoon(90000);
      } else if (!shihabRelayPollTimer && shihabRuntimeState.shihabIntegrationEnabled) {
        shihabScheduleNextRelayPoll();
      }
    } else {
      shihabRuntimeState.mehediDesktopOnline = false;
      shihabRuntimeState.shihabLastConfigSyncMs = Date.now();
    }
    await shihabSyncDeclarativeCaptureOpenedFilesRule();
    mehediUpdateToolbarBadgeForTab(null);
    return mehediReply;
  })();
  shihabConfigSyncInFlight = shihabSyncPromise;
  try {
    return await shihabSyncPromise;
  } finally {
    if (shihabConfigSyncInFlight === shihabSyncPromise) {
      shihabConfigSyncInFlight = null;
    }
  }
}

async function shihabInjectScriptWithFrame0Fallback(shihabTabId, shihabFiles, shihabWorld) {
  const shihabBuildOpts = (shihabAllFrames) => {
    const shihabOpts = {
      target: { tabId: shihabTabId, allFrames: shihabAllFrames },
      files: shihabFiles
    };
    if (shihabWorld) {
      shihabOpts.world = shihabWorld;
    }
    return shihabOpts;
  };
  try {
    await chrome.scripting.executeScript(shihabBuildOpts(true));
  } catch (_) {
    try {
      await chrome.scripting.executeScript(shihabBuildOpts(false));
    } catch (_) {}
  }
}

async function shihabInjectContentScriptIntoExistingTabs() {
  if (!chrome.scripting || typeof chrome.scripting.executeScript !== "function") {
    return;
  }
  try {
    const mehediTabs = await chrome.tabs.query({ url: ["http://*/*", "https://*/*"] });
    const shihabCandidates = mehediTabs.filter(
      (t) => t && typeof t.id === "number" && t.id >= 0 && !t.discarded && typeof t.url === "string" && /^https?:\/\//i.test(t.url)
    );
    const SHIHAB_INJECT_CONCURRENCY = 8;
    let shihabCursor = 0;
    const mehediWorker = async () => {
      while (shihabCursor < shihabCandidates.length) {
        const shihabTab = shihabCandidates[shihabCursor++];
        if (!shihabTab) continue;
        let mehediAlreadyAlive = false;
        try {
          const shihabPing = await chrome.tabs.sendMessage(
            shihabTab.id,
            { shihabCmd: "shihab_ping_content_alive" },
            { frameId: 0 }
          );
          mehediAlreadyAlive = Boolean(shihabPing && shihabPing.ok);
        } catch (_) {}
        if (mehediAlreadyAlive) {
          continue;
        }
        await Promise.allSettled([
          shihabInjectScriptWithFrame0Fallback(shihabTab.id, ["mehedi_page_hook.js"], "MAIN"),
          shihabInjectScriptWithFrame0Fallback(shihabTab.id, ["mehedi_content.js"], null)
        ]);
      }
    };
    const shihabWorkers = [];
    const shihabPoolSize = Math.min(SHIHAB_INJECT_CONCURRENCY, shihabCandidates.length);
    for (let i = 0; i < shihabPoolSize; i++) {
      shihabWorkers.push(mehediWorker());
    }
    await Promise.all(shihabWorkers);
  } catch (_) {}
}

function shihabIsTabIncognito(shihabTabId, shihabExplicitFlag) {
  if (typeof shihabExplicitFlag === "boolean") return shihabExplicitFlag;
  return typeof shihabTabId === "number" && shihabTabId >= 0 && shihabRuntimeState.shihabIncognitoTabIds.has(shihabTabId);
}

function shihabScopedCacheKey(shihabUrl, shihabIsIncognito) {
  return (shihabIsIncognito ? "inc:" : "std:") + String(shihabUrl || "");
}

try {
  chrome.tabs.query({}, (tabs) => {
    if (Array.isArray(tabs)) {
      for (const t of tabs) {
        if (t && t.incognito && typeof t.id === "number") {
          shihabRuntimeState.shihabIncognitoTabIds.add(t.id);
        }
      }
    }
  });
  chrome.tabs.onCreated.addListener((t) => {
    if (t && t.incognito && typeof t.id === "number") {
      shihabRuntimeState.shihabIncognitoTabIds.add(t.id);
    }
  });
} catch (_) {}

const shihabServersReadyPromise = (async () => {
  try {
    const stored = await chrome.storage.local.get(["shihabPairedServers", "shihabActiveServerId"]);
    if (stored && Array.isArray(stored.shihabPairedServers)) {
      shihabRuntimeState.shihabPairedServers = stored.shihabPairedServers.filter((s) => s && s.id && s.baseUrl && s.token);
    }
    if (stored && typeof stored.shihabActiveServerId === "string" && stored.shihabActiveServerId) {
      shihabRuntimeState.shihabActiveServerId = stored.shihabActiveServerId;
    }
  } catch (_) {}
})();

function shihabGetActiveRemoteServer() {
  if (!shihabRuntimeState.shihabActiveServerId || shihabRuntimeState.shihabActiveServerId === "local") {
    return null;
  }
  return shihabRuntimeState.shihabPairedServers.find((s) => s.id === shihabRuntimeState.shihabActiveServerId) || null;
}

function shihabIsPrivateCookieStore(shihabStore) {
  if (!shihabStore || typeof shihabStore.id !== "string" || !shihabStore.id) return false;
  const shihabId = shihabStore.id;
  if (shihabId === "firefox-private" || shihabId.startsWith("firefox-private")) return true;
  // Firefox default & Multi-Account Container stores are NEVER private/incognito
  if (shihabId === "0" || shihabId === "firefox-default" || shihabId.startsWith("firefox-container-")) return false;
  // Chromium incognito cookie stores use positive integer IDs (e.g. "1")
  return /^[1-9]\d*$/.test(shihabId);
}

async function mehediBuildCookieHeaderForUrl(shihabUrl, shihabIsIncognito, shihabTabId) {
  try {
    let mehediQuery = { url: shihabUrl };
    if (chrome.cookies && typeof chrome.cookies.getAllCookieStores === "function") {
      const shihabStores = await chrome.cookies.getAllCookieStores();
      if (Array.isArray(shihabStores) && shihabStores.length > 0) {
        if (shihabIsIncognito) {
          let incStore = null;
          if (typeof shihabTabId === "number" && shihabTabId >= 0) {
            incStore = shihabStores.find(
              (st) => shihabIsPrivateCookieStore(st) && Array.isArray(st.tabIds) && st.tabIds.includes(shihabTabId)
            );
          }
          if (!incStore) {
            incStore = shihabStores.find((st) => shihabIsPrivateCookieStore(st));
          }
          if (!incStore) {
            return "";
          }
          mehediQuery.storeId = incStore.id;
        } else {
          let normalStore = null;
          if (typeof shihabTabId === "number" && shihabTabId >= 0) {
            normalStore = shihabStores.find(
              (st) => st && !shihabIsPrivateCookieStore(st) && Array.isArray(st.tabIds) && st.tabIds.includes(shihabTabId)
            );
          }
          if (!normalStore) {
            normalStore = shihabStores.find((st) => st && (st.id === "0" || st.id === "firefox-default"));
          }
          if (normalStore) {
            mehediQuery.storeId = normalStore.id;
          }
        }
      } else if (shihabIsIncognito) {
        return "";
      }
    } else if (shihabIsIncognito) {
      return "";
    }

    const mehediCookies = await chrome.cookies.getAll(mehediQuery);
    if (!mehediCookies || mehediCookies.length === 0) {
      return "";
    }
    return mehediCookies.map((shihabCookie) => `${shihabCookie.name}=${shihabCookie.value}`).join("; ");
  } catch (_) {
    return "";
  }
}

async function shihabDispatchSingleUrlToDesktopDetailed(mehediCaptureParams) {
  const shihabUrl = mehediCaptureParams.shihabUrl || "";
  const mehediIsMagnet = /^magnet:\?/i.test(shihabUrl);
  const shihabIsHttp = /^https?:\/\//i.test(shihabUrl);
  const mehediIsFtp = /^ftps?:\/\//i.test(shihabUrl);
  if (!shihabIsHttp && !mehediIsFtp && !mehediIsMagnet) {
    return { ok: false, message: "Unsupported URL scheme." };
  }

  const shihabIncog = shihabIsTabIncognito(mehediCaptureParams.shihabTabId, mehediCaptureParams.shihabIncognito);
  const shihabNormRes = shihabIsHttp ? shihabNormalizeMediaStreamUrl(shihabUrl) : { shihabCleanUrl: shihabUrl, mehediWasSliced: false };
  const shihabNormUrlForKey = shihabNormRes.shihabCleanUrl;
  const shihabHasRemovedMediaSliceParam =
    shihabNormRes.mehediWasSliced ||
    (shihabIsHttp && /(?:[?&])(?:bytestart|byteend|alr)=/i.test(shihabUrl) && shihabNormUrlForKey !== shihabUrl);
  const shihabDispatchUrl = shihabHasRemovedMediaSliceParam ? shihabNormUrlForKey : shihabUrl;
  const shihabCacheKey = shihabScopedCacheKey(shihabNormUrlForKey, shihabIncog);
  const shihabRawCacheKey = shihabScopedCacheKey(shihabUrl, shihabIncog);
  const mehediHdrInfo = shihabIsHttp
    ? (shihabRuntimeState.shihabRequestHeadersByUrl.get(shihabCacheKey) ||
       shihabRuntimeState.shihabRequestHeadersByUrl.get(shihabRawCacheKey) || null)
    : null;
  const shihabUrlMeta = shihabIsHttp
    ? mehediInspectUrlQueryMetadata(shihabUrl)
    : { mehediIsGoogleVideo: false, shihabExtOverride: "", shihabClenBytes: -1, shihabResolution: "" };

  let mehediResolvedFileName = mehediCaptureParams.shihabFileName || "";
  if (!mehediIsMagnet && (!mehediResolvedFileName || shihabIsGibberishOrCdnFileName(mehediResolvedFileName))) {
    if (mehediCaptureParams.mehediTabTitle) {
      const shihabExt = shihabUrlMeta.shihabExtOverride || shihabExtractExtensionFromUrlOrName(shihabUrl, mehediResolvedFileName) || "mp4";
      const mehediCleanStem = mehediSanitizeVideoTitleForFile(mehediCaptureParams.mehediTabTitle, mehediCaptureParams.mehediReferrer || "");
      mehediResolvedFileName = `${mehediCleanStem}.${shihabExt}`;
    }
  }

  // If a paired remote MDM server is selected in the popup, dispatch directly to it!
  await shihabServersReadyPromise;
  const shihabRemoteSrv = shihabGetActiveRemoteServer();
  if (shihabRemoteSrv) {
    const shihabRemCtl = new AbortController();
    const shihabRemTimer = setTimeout(() => shihabRemCtl.abort(), 6000);
    try {
      const mehediBase = String(shihabRemoteSrv.baseUrl || "").replace(/\/+$/, "");
      const shihabRemResp = await fetch(`${mehediBase}/api/add`, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "Authorization": `Bearer ${shihabRemoteSrv.token}`
        },
        signal: shihabRemCtl.signal,
        body: JSON.stringify({
          url: shihabDispatchUrl,
          fileName: mehediResolvedFileName,
          incognito: shihabIncog
        })
      });
      if (shihabRemResp && shihabRemResp.ok) {
        return { ok: true, message: "" };
      }
      let shihabRemErr = "";
      try {
        const shihabRemJson = await shihabRemResp.json();
        if (shihabRemJson && typeof shihabRemJson === "object") {
          shihabRemErr = String(shihabRemJson.message || shihabRemJson.error || "").trim();
        }
      } catch (_) {}
      return { ok: false, message: shihabRemErr || `Remote server error (HTTP ${shihabRemResp.status})` };
    } catch (_) {
      return { ok: false, message: "Cannot reach remote MDM server." };
    } finally {
      clearTimeout(shihabRemTimer);
    }
  }

  const shihabOmitCookies = !shihabIsHttp
    ? true
    : (typeof mehediCaptureParams.mehediOmitCookies === "boolean"
      ? mehediCaptureParams.mehediOmitCookies
      : (mehediHdrInfo ? !mehediHdrInfo.shihabHadCookie : shihabUrlMeta.mehediIsGoogleVideo));

  const mehediHasMobileUa = Boolean(mehediCaptureParams.mehediUserAgent);
  const mehediOrigin = mehediHasMobileUa
    ? ""
    : (mehediCaptureParams.shihabOrigin ||
       (mehediHdrInfo && mehediHdrInfo.shihabOrigin) ||
       (shihabUrlMeta.mehediIsGoogleVideo ? "https://www.youtube.com" : ""));

  const shihabEffectiveReferrer =
    mehediCaptureParams.mehediReferrer ||
    (mehediHdrInfo && mehediHdrInfo.mehediReferer) ||
    (shihabUrlMeta.mehediIsGoogleVideo ? "https://www.youtube.com/" : "");

  const mehediCookieHeader = shihabOmitCookies ? "" : await mehediBuildCookieHeaderForUrl(shihabUrl, shihabIncog, mehediCaptureParams.shihabTabId);
  const shihabKnownSize = Number(mehediCaptureParams.shihabFileSize || -1) > 0
    ? Number(mehediCaptureParams.shihabFileSize)
    : (shihabUrlMeta.shihabClenBytes > 0 ? shihabUrlMeta.shihabClenBytes : -1);

  let mehediResolvedPostBody = String(mehediCaptureParams.shihabPostBody || "");
  if (!mehediResolvedPostBody && shihabIsHttp) {
    const shihabPostRec = shihabRuntimeState.shihabPostBodyByUrl.get(shihabCacheKey);
    if (shihabPostRec && (Date.now() - shihabPostRec.mehediSeenAtMs) < 60000) {
      mehediResolvedPostBody = shihabPostRec.shihabBody || "";
    }
  }

  const shihabPayload = {
    url: shihabDispatchUrl,
    referrer: shihabEffectiveReferrer,
    cookies: mehediCookieHeader,
    userAgent: mehediCaptureParams.mehediUserAgent || navigator.userAgent,
    fileName: mehediResolvedFileName,
    mimeType: mehediCaptureParams.mehediMimeType || "",
    fileSize: shihabKnownSize,
    tabTitle: mehediCaptureParams.mehediTabTitle || "",
    silentMode: Boolean(mehediCaptureParams.shihabSilentMode),
    origin: mehediOrigin,
    omitCookies: shihabOmitCookies,
    audioUrl: mehediCaptureParams.mehediAudioCompanionUrl || "",
    audioSize: Number(mehediCaptureParams.shihabAudioCompanionBytes || -1),
    tabId: typeof mehediCaptureParams.shihabTabId === "number" ? mehediCaptureParams.shihabTabId : -1,
    qualityLabel: mehediCaptureParams.shihabQualityLabel || shihabUrlMeta.shihabResolution || "",
    incognito: shihabIncog,
    postBody: mehediResolvedPostBody
  };

  const mehediAck = await mehediCallDesktopBridge("/shihab/capture", "POST", shihabPayload);
  if (mehediAck && mehediAck.ok) {
    shihabRuntimeState.mehediDesktopOnline = true;
    mehediUpdateToolbarBadgeForTab(null);
    shihabKickRelayPollerSoon();
    return { ok: true, message: "" };
  }
  if (mehediAck && typeof mehediAck === "object") {
    const shihabBridgeErr = String(mehediAck.message || mehediAck.error || "").trim();
    return {
      ok: false,
      message: shihabBridgeErr || "Download rejected by MHS Download Manager."
    };
  }
  return {
    ok: false,
    message: shihabRuntimeState.shihabBridgeAuthFailed
      ? "Native Host needed — open mdm.exe → Options → Register"
      : "Launch mdm.exe (MHS Download Manager) first to receive downloads."
  };
}

async function shihabDispatchSingleUrlToDesktop(mehediCaptureParams) {
  const shihabRes = await shihabDispatchSingleUrlToDesktopDetailed(mehediCaptureParams);
  return Boolean(shihabRes && shihabRes.ok);
}

// Browser-Tab / Service-Worker Fetch Relay for session-bound CDN streams (eliminates 403 Forbidden!)
function shihabIsSafeHttpOrHttpsUrl(mehediUrl) {
  if (!mehediUrl || typeof mehediUrl !== "string") return false;
  try {
    const shihabParsed = new URL(mehediUrl);
    return shihabParsed.protocol === "http:" || shihabParsed.protocol === "https:";
  } catch (_) {
    return false;
  }
}

async function mehediExecuteRelayJobInServiceWorker(shihabJob) {
  const mehediJobId = String((shihabJob && shihabJob.jobId) || "").trim();
  const shihabRawUrl = String((shihabJob && shihabJob.url) || "").trim();
  const shihabJobTabId = (shihabJob && typeof shihabJob.tabId === "number" && shihabJob.tabId >= 0) ? shihabJob.tabId : -1;
  const shihabAuthTabUrl = shihabJobTabId >= 0 ? await shihabResolveAuthoritativeTabUrl(shihabJobTabId) : "";
  const shihabAllowRoutablePrivateLan = shihabIsRoutablePrivateLanUrl(shihabAuthTabUrl);
  if (!mehediJobId || !shihabIsSafeHttpOrHttpsUrl(shihabRawUrl) || shihabIsDisallowedPrivateOrLocalUrl(shihabRawUrl, shihabAllowRoutablePrivateLan)) {
    throw new Error("Blocked invalid relay job target");
  }
  const mehediOmit = Boolean(shihabJob.omitCookies);
  let shihabTotalBytes = Number(shihabJob.totalBytes || -1);
  const mehediIsGv = shihabRawUrl.includes("googlevideo.com") || shihabRawUrl.includes("/videoplayback");

  const SHIHAB_RELAY_SLICE = 2 * 1024 * 1024;
  let mehediOffset = 0;

  while (true) {
    if (shihabTotalBytes > 0 && mehediOffset >= shihabTotalBytes) {
      break;
    }
    const shihabEnd = shihabTotalBytes > 0
      ? Math.min(shihabTotalBytes - 1, mehediOffset + SHIHAB_RELAY_SLICE - 1)
      : (mehediOffset + SHIHAB_RELAY_SLICE - 1);

    const mehediSliceUrl = mehediIsGv
      ? (shihabRawUrl + (shihabRawUrl.includes("?") ? "&" : "?") + `range=${mehediOffset}-${shihabEnd}`)
      : shihabRawUrl;

    const shihabHeaders = {};
    if (!mehediIsGv) {
      shihabHeaders["Range"] = `bytes=${mehediOffset}-${shihabEnd}`;
    }

    const mehediResp = await shihabSafeBgFetch(mehediSliceUrl, {
      method: "GET",
      headers: shihabHeaders,
      credentials: mehediOmit ? "omit" : "include",
      allowRoutablePrivateLan: shihabAllowRoutablePrivateLan
    }, 5);

    if (!mehediResp.ok && mehediResp.status !== 206) {
      throw new Error(`HTTP ${mehediResp.status}`);
    }

    const shihabCr = mehediResp.headers.get("content-range") || "";
    const shihabCrMatch = shihabCr.match(/bytes\s+\d+-\d+\/(\d+)/i);
    if (mehediResp.status === 206 && shihabCrMatch) {
      const shihabParsedTot = parseInt(shihabCrMatch[1], 10);
      if (Number.isFinite(shihabParsedTot) && shihabParsedTot > 0) {
        shihabTotalBytes = shihabParsedTot;
      }
    } else if (shihabTotalBytes <= 0) {
      const mehediSlash = shihabCr.lastIndexOf("/");
      if (mehediSlash > 0) {
        const shihabParsedTot = parseInt(shihabCr.slice(mehediSlash + 1).trim(), 10);
        if (Number.isFinite(shihabParsedTot) && shihabParsedTot > 0) shihabTotalBytes = shihabParsedTot;
      } else if (mehediResp.status === 200 && !mehediIsGv) {
        const mehediCl = parseInt(mehediResp.headers.get("content-length") || "-1", 10);
        if (Number.isFinite(mehediCl) && mehediCl > 0) shihabTotalBytes = mehediCl;
      }
    }

    const shihabBuf = await mehediResp.arrayBuffer();
    if (shihabBuf.byteLength === 0) {
      break;
    }

    const mehediPostResp = await mehediAuthenticatedBridgeFetch(
      `/shihab/relay-chunk?jobId=${encodeURIComponent(mehediJobId)}&offset=${mehediOffset}&total=${shihabTotalBytes}`,
      {
        method: "POST",
        headers: { "Content-Type": "application/octet-stream" },
        body: shihabBuf
      }
    );
    if (mehediPostResp.status === 410) {
      // Cancelled by user in mdm.exe
      return;
    }
    if (!mehediPostResp.ok) {
      throw new Error("Bridge chunk write failed");
    }

    mehediOffset += shihabBuf.byteLength;
    if (!mehediIsGv && mehediResp.status === 200) {
      break;
    }
    if (shihabTotalBytes <= 0 && shihabBuf.byteLength < SHIHAB_RELAY_SLICE) {
      break;
    }
  }

  await mehediAuthenticatedBridgeFetch(
    `/shihab/relay-done?jobId=${encodeURIComponent(mehediJobId)}&ok=1`,
    { method: "POST", headers: { "Content-Type": "application/json" }, body: "{}" }
  );
}

async function shihabHandleSingleRelayJob(mehediJob) {
  if (!mehediJob || !mehediJob.jobId || shihabRuntimeState.mehediActiveRelayJobIds.has(mehediJob.jobId)) {
    return;
  }
  shihabRuntimeState.mehediActiveRelayJobIds.add(mehediJob.jobId);
  shihabRuntimeState.mehediRelayHotUntilMs = Math.max(shihabRuntimeState.mehediRelayHotUntilMs, Date.now() + 90000);

  try {
    let shihabHandledInTab = false;
    if (typeof mehediJob.tabId === "number" && mehediJob.tabId >= 0) {
      const shihabAuthTabUrl = await shihabResolveAuthoritativeTabUrl(mehediJob.tabId);
      const shihabAllowRoutablePrivateLan = shihabIsRoutablePrivateLanUrl(shihabAuthTabUrl);
      const shihabJobUrl = String((mehediJob && mehediJob.url) || "").trim();
      if (!shihabIsSafeHttpOrHttpsUrl(shihabJobUrl) || shihabIsDisallowedPrivateOrLocalUrl(shihabJobUrl, shihabAllowRoutablePrivateLan)) {
        throw new Error("Blocked invalid relay job target");
      }
      shihabRuntimeState.activeRelayJobOwnerTabById.set(mehediJob.jobId, mehediJob.tabId);
      const shihabTabRecs = shihabRuntimeState.mehediDetectedStreamsByTab.get(mehediJob.tabId) || [];
      const mehediMatchRec = shihabTabRecs.find((r) => r && r.shihabStreamUrl === mehediJob.url);
      const shihabPreferredFrames = [];
      if (mehediMatchRec && typeof mehediMatchRec.shihabFrameId === "number" && mehediMatchRec.shihabFrameId > 0) {
        shihabPreferredFrames.push(mehediMatchRec.shihabFrameId);
      }
      shihabPreferredFrames.push(0);
      for (const mehediTargetFrameId of shihabPreferredFrames) {
        try {
          const mehediTabAck = await chrome.tabs.sendMessage(
            mehediJob.tabId,
            {
              shihabCmd: "mehedi_exec_tab_relay_job",
              mehediJob: mehediJob
            },
            { frameId: mehediTargetFrameId }
          );
          if (mehediTabAck && mehediTabAck.ok) {
            shihabHandledInTab = true;
            break;
          }
        } catch (_) {}
      }
      if (!shihabHandledInTab) {
        shihabRuntimeState.activeRelayJobOwnerTabById.delete(mehediJob.jobId);
      }
    }

    if (!shihabHandledInTab) {
      await mehediExecuteRelayJobInServiceWorker(mehediJob);
    }
  } catch (shihabRelayErr) {
    try {
      await mehediAuthenticatedBridgeFetch(
        `/shihab/relay-done?jobId=${encodeURIComponent(mehediJob.jobId)}&ok=0&error=${encodeURIComponent(shihabRelayErr.message || "Relay failed")}`,
        { method: "POST", headers: { "Content-Type": "application/json" }, body: "{}" }
      );
    } catch (_) {}
  } finally {
    shihabRuntimeState.activeRelayJobOwnerTabById.delete(mehediJob.jobId);
    shihabRuntimeState.mehediActiveRelayJobIds.delete(mehediJob.jobId);
  }
}

let mehediRelayPollBusy = false;
let shihabRelayPollTimer = null;
let shihabRelayBackoffMs = 1000;
let shihabRelayConsecutiveFailures = 0;

async function shihabPollDesktopRelayJobs() {
  if (mehediRelayPollBusy) return;
  if (!shihabRuntimeState.mehediDesktopOnline || !shihabRuntimeState.shihabIntegrationEnabled) {
    return;
  }
  mehediRelayPollBusy = true;
  let shihabSawJobs = false;
  let shihabOverrideDelayMs = undefined;
  try {
    const shihabNow = Date.now();
    const shihabIsHot =
      shihabRuntimeState.mehediActiveRelayJobIds.size > 0 ||
      shihabNow < shihabRuntimeState.mehediRelayHotUntilMs;
    // Use 20s server-side long-poll when idle (only ~3 loopback requests/min with <5ms wakeup on Resume/Retry/Queue)
    // and stop completely whenever mdm.exe is offline or integration is paused.
    const shihabWaitParam = shihabIsHot ? 5000 : 20000;
    const shihabTimeoutMs = shihabWaitParam + 3500;
    const shihabReply = await mehediCallDesktopBridge(`/shihab/relay-jobs?wait=${shihabWaitParam}`, "GET", null, shihabTimeoutMs);
    if (shihabReply && shihabReply.ok && Array.isArray(shihabReply.jobs)) {
      shihabRelayConsecutiveFailures = 0;
      shihabRuntimeState.mehediDesktopOnline = true;
      if (shihabReply.jobs.length > 0) {
        shihabSawJobs = true;
        shihabRelayBackoffMs = 1000;
        shihabRuntimeState.mehediRelayHotUntilMs = Math.max(shihabRuntimeState.mehediRelayHotUntilMs, Date.now() + 90000);
      }
      for (const mehediJob of shihabReply.jobs) {
        shihabHandleSingleRelayJob(mehediJob);
      }
    } else if (!shihabReply) {
      shihabRelayConsecutiveFailures += 1;
      shihabRelayBackoffMs = Math.min(30000, Math.max(2000, shihabRelayBackoffMs * 2));
      if (shihabRelayConsecutiveFailures >= 2) {
        const shihabPingCheck = await mehediCallDesktopBridge("/shihab/ping", "GET", null, 1200);
        if (shihabPingCheck && shihabPingCheck.ok) {
          shihabRuntimeState.mehediDesktopOnline = true;
          shihabOverrideDelayMs = shihabRuntimeState.shihabBridgeAuthFailed
            ? Math.max(10000, shihabRelayBackoffMs)
            : shihabRelayBackoffMs;
        } else {
          shihabRelayConsecutiveFailures = 0;
          shihabRuntimeState.mehediDesktopOnline = false;
          mehediUpdateToolbarBadgeForTab(null);
        }
      } else {
        shihabOverrideDelayMs = shihabRelayBackoffMs;
      }
    } else {
      shihabRelayBackoffMs = Math.min(30000, Math.max(2000, shihabRelayBackoffMs * 2));
      shihabOverrideDelayMs = shihabRelayBackoffMs;
    }
  } catch (_) {
    shihabRelayConsecutiveFailures += 1;
    shihabRelayBackoffMs = Math.min(30000, Math.max(2000, shihabRelayBackoffMs * 2));
    shihabOverrideDelayMs = shihabRelayBackoffMs;
  } finally {
    mehediRelayPollBusy = false;
    if (!shihabSawJobs && shihabRuntimeState.mehediActiveRelayJobIds.size === 0 && typeof shihabOverrideDelayMs !== "number") {
      shihabRelayBackoffMs = Math.min(15000, Math.max(1500, shihabRelayBackoffMs * 2));
    }
    shihabScheduleNextRelayPoll(shihabOverrideDelayMs);
  }
}

function shihabScheduleNextRelayPoll(mehediOverrideMs) {
  if (shihabRelayPollTimer) {
    clearTimeout(shihabRelayPollTimer);
    shihabRelayPollTimer = null;
  }
  if (!shihabRuntimeState.mehediDesktopOnline || !shihabRuntimeState.shihabIntegrationEnabled) {
    shihabRelayBackoffMs = 1000;
    shihabRelayConsecutiveFailures = 0;
    return;
  }
  const shihabNow = Date.now();
  const shihabIsHot =
    shihabRuntimeState.mehediActiveRelayJobIds.size > 0 ||
    shihabNow < shihabRuntimeState.mehediRelayHotUntilMs;
  const mehediDelayMs = typeof mehediOverrideMs === "number"
    ? mehediOverrideMs
    : (shihabIsHot ? 250 : Math.max(1500, Math.min(15000, shihabRelayBackoffMs)));
  shihabRelayPollTimer = setTimeout(() => {
    shihabRelayPollTimer = null;
    shihabPollDesktopRelayJobs();
  }, mehediDelayMs);
}

function shihabKickRelayPollerSoon(mehediHotDurationMs) {
  const shihabWindowMs = Math.max(20000, Number(mehediHotDurationMs || 90000));
  shihabRuntimeState.mehediRelayHotUntilMs = Math.max(
    shihabRuntimeState.mehediRelayHotUntilMs,
    Date.now() + shihabWindowMs
  );
  shihabRelayBackoffMs = 1000;
  shihabRelayConsecutiveFailures = 0;
  shihabScheduleNextRelayPoll(150);
}

let shihabContextMenuQueue = Promise.resolve();
let shihabContextMenuGen = 0;

function mehediInstallContextMenus(customCsv) {
  const rawCsv = typeof customCsv === "string" ? customCsv : shihabRuntimeState.shihabContextMenuItemsCsv;
  const csvLower = String(rawCsv || "").toLowerCase();
  const hasFilter = csvLower.trim().length > 0;
  const showSingle = !hasFilter || csvLower.includes("download with mhs") || csvLower.includes("download video");
  const showAll = !hasFilter || csvLower.includes("all links");
  const showSelected = !hasFilter || csvLower.includes("selected") || csvLower.includes("all links");
  const myGen = ++shihabContextMenuGen;

  shihabContextMenuQueue = shihabContextMenuQueue.then(() => new Promise((resolve) => {
    if (myGen !== shihabContextMenuGen) {
      resolve();
      return;
    }
    const safeCreate = (opts) => {
      try {
        chrome.contextMenus.create(opts, () => {
          void chrome.runtime.lastError;
        });
      } catch (_) {}
    };
    try {
      chrome.contextMenus.removeAll(() => {
        void chrome.runtime.lastError;
        if (myGen !== shihabContextMenuGen) {
          resolve();
          return;
        }
        if (showSingle) {
          safeCreate({
            id: "shihab_download_single_link",
            title: "Download with MHS Download Manager",
            contexts: ["link", "video", "audio", "image"]
          });
        }
        if (showAll) {
          safeCreate({
            id: "mehedi_download_all_links",
            title: "Download all links with MHS Download Manager",
            contexts: ["page", "frame"]
          });
        }
        if (showSelected) {
          safeCreate({
            id: "shihab_download_selected_links",
            title: "Download selected links with MHS Download Manager",
            contexts: ["selection"]
          });
        }
        safeCreate({
          id: "shihab_exclude_current_site",
          title: "Never capture downloads from this site",
          contexts: ["page", "frame"]
        });
        resolve();
      });
    } catch (_) {
      resolve();
    }
  }));
}

let shihabInitialDownloadsSeedPromise = null;

function shihabPruneExpiredGestureMaps(mehediNowMs) {
  for (const [shihabTabK, mehediExp] of shihabRuntimeState.mehediTrustedGestureUntilByTab.entries()) {
    if (mehediExp <= mehediNowMs) shihabRuntimeState.mehediTrustedGestureUntilByTab.delete(shihabTabK);
  }
  for (const [shihabHostK, mehediExp] of shihabRuntimeState.mehediTrustedGestureByHost.entries()) {
    if (mehediExp <= mehediNowMs) shihabRuntimeState.mehediTrustedGestureByHost.delete(shihabHostK);
  }
  for (const [shihabUrlK, mehediExp] of shihabRuntimeState.mehediTrustedClickedUrls.entries()) {
    if (mehediExp <= mehediNowMs) shihabRuntimeState.mehediTrustedClickedUrls.delete(shihabUrlK);
  }
  for (const [shihabNewTabK, mehediCreated] of shihabRuntimeState.mehediUserCreatedNewTabs.entries()) {
    if (mehediNowMs - mehediCreated > 45000) shihabRuntimeState.mehediUserCreatedNewTabs.delete(shihabNewTabK);
  }
}

let shihabPersistSessionTimer = null;
let shihabLastDownloadGuardInitMs = 0;

function shihabFlushSessionDownloadStateNow() {
  if (shihabPersistSessionTimer) {
    clearTimeout(shihabPersistSessionTimer);
    shihabPersistSessionTimer = null;
  }
  if (!chrome.storage || !chrome.storage.session) return;
  const mehediNow = Date.now();
  shihabPruneExpiredGestureMaps(mehediNow);
  chrome.storage.session.set({
    shihabSessionBootDone: true,
    mehediBrowserStartupUntilMs: shihabRuntimeState.mehediBrowserStartupUntilMs,
    mehediHasTrustedClickInSession: shihabRuntimeState.mehediHasTrustedClickInSession,
    shihabHandledIds: Array.from(shihabRuntimeState.shihabHandledDownloadIds).slice(-500),
    mehediTabGestures: Array.from(shihabRuntimeState.mehediTrustedGestureUntilByTab.entries()),
    mehediHostGestures: Array.from(shihabRuntimeState.mehediTrustedGestureByHost.entries()),
    mehediClickedUrls: Array.from(shihabRuntimeState.mehediTrustedClickedUrls.entries())
  }).catch(() => {});
}

function shihabPersistSessionDownloadState() {
  if (!chrome.storage || !chrome.storage.session) return;
  if (shihabPersistSessionTimer) return;
  shihabPersistSessionTimer = setTimeout(() => {
    shihabPersistSessionTimer = null;
    shihabFlushSessionDownloadStateNow();
  }, 1200);
}

function shihabAddHandledDownloadIdBounded(mehediDlId) {
  if (typeof mehediDlId !== "number") return;
  shihabRuntimeState.shihabHandledDownloadIds.add(mehediDlId);
  while (shihabRuntimeState.shihabHandledDownloadIds.size > 500) {
    const shihabOldest = shihabRuntimeState.shihabHandledDownloadIds.values().next().value;
    shihabRuntimeState.shihabHandledDownloadIds.delete(shihabOldest);
  }
}

function shihabMarkDownloadIdHandled(mehediDlId) {
  if (typeof mehediDlId !== "number") return;
  shihabAddHandledDownloadIdBounded(mehediDlId);
  shihabPersistSessionDownloadState();
}

function mehediRecordTrustedUserGesture(shihabTabId, mehediPageUrl, shihabClickedHref) {
  const mehediNow = Date.now();
  shihabRuntimeState.mehediHasTrustedClickInSession = true;
  shihabRuntimeState.mehediLastTrustedGestureGlobalMs = mehediNow;
  shihabRuntimeState.mehediBrowserStartupUntilMs = 0;

  if (typeof shihabTabId === "number" && shihabTabId >= 0) {
    shihabRuntimeState.mehediTrustedGestureUntilByTab.set(shihabTabId, mehediNow + 30000);
  }
  for (const shihabCandidateUrl of [mehediPageUrl, shihabClickedHref]) {
    if (!shihabCandidateUrl || typeof shihabCandidateUrl !== "string") continue;
    try {
      const mehediHost = new URL(shihabCandidateUrl).hostname.toLowerCase();
      if (mehediHost) {
        shihabRuntimeState.mehediTrustedGestureByHost.set(mehediHost, mehediNow + 30000);
      }
    } catch (_) {}
  }
  if (shihabClickedHref && (shihabClickedHref.startsWith("http://") || shihabClickedHref.startsWith("https://"))) {
    shihabRuntimeState.mehediTrustedClickedUrls.set(shihabClickedHref, mehediNow + 45000);
  }
  shihabPersistSessionDownloadState();
}

async function mehediInitializeDownloadSessionGuard(shihabForceFreshBrowserBoot) {
  const mehediNow = Date.now();
  if (!shihabForceFreshBrowserBoot && shihabInitialDownloadsSeedPromise && (mehediNow - shihabLastDownloadGuardInitMs) < 3000) {
    return shihabInitialDownloadsSeedPromise;
  }
  shihabLastDownloadGuardInitMs = mehediNow;
  let shihabIsFreshBrowserLaunch = Boolean(shihabForceFreshBrowserBoot);

  if (chrome.storage && chrome.storage.session) {
    try {
      const mehediSess = await chrome.storage.session.get([
        "shihabSessionBootDone",
        "mehediBrowserStartupUntilMs",
        "mehediHasTrustedClickInSession",
        "shihabHandledIds",
        "mehediTabGestures",
        "mehediHostGestures",
        "mehediClickedUrls"
      ]);
      if (!shihabForceFreshBrowserBoot && mehediSess && mehediSess.shihabSessionBootDone) {
        shihabRuntimeState.mehediBrowserStartupUntilMs = Number(mehediSess.mehediBrowserStartupUntilMs || 0);
        shihabRuntimeState.mehediHasTrustedClickInSession = Boolean(mehediSess.mehediHasTrustedClickInSession);
        if (Array.isArray(mehediSess.shihabHandledIds)) {
          for (const shihabOldId of mehediSess.shihabHandledIds) {
            if (typeof shihabOldId === "number") shihabAddHandledDownloadIdBounded(shihabOldId);
          }
        }
        if (Array.isArray(mehediSess.mehediTabGestures)) {
          for (const [mehediTId, shihabExp] of mehediSess.mehediTabGestures) {
            if (shihabExp > mehediNow) shihabRuntimeState.mehediTrustedGestureUntilByTab.set(mehediTId, shihabExp);
          }
        }
        if (Array.isArray(mehediSess.mehediHostGestures)) {
          for (const [mehediHost, shihabExp] of mehediSess.mehediHostGestures) {
            if (shihabExp > mehediNow) shihabRuntimeState.mehediTrustedGestureByHost.set(mehediHost, shihabExp);
          }
        }
        if (Array.isArray(mehediSess.mehediClickedUrls)) {
          for (const [mehediU, shihabExp] of mehediSess.mehediClickedUrls) {
            if (shihabExp > mehediNow) shihabRuntimeState.mehediTrustedClickedUrls.set(mehediU, shihabExp);
          }
        }
      } else {
        shihabIsFreshBrowserLaunch = true;
      }
    } catch (_) {
      shihabIsFreshBrowserLaunch = true;
    }
  } else if (shihabForceFreshBrowserBoot) {
    shihabIsFreshBrowserLaunch = true;
  }

  if (shihabIsFreshBrowserLaunch) {
    // Only apply the 10s browser-boot suppression on actual browser startup (onStartup),
    // NOT on extension reload / update / SW wake where user clicks happen immediately!
    shihabRuntimeState.mehediBrowserStartupUntilMs = shihabForceFreshBrowserBoot ? (Date.now() + 10000) : 0;
    shihabRuntimeState.mehediHasTrustedClickInSession = false;
    shihabRuntimeState.mehediTrustedGestureUntilByTab.clear();
    shihabRuntimeState.mehediTrustedGestureByHost.clear();
    shihabRuntimeState.mehediTrustedClickedUrls.clear();
    shihabRuntimeState.mehediUserCreatedNewTabs.clear();
  }

  try {
    const mehediExistingDownloads = await new Promise((shihabResolve) => {
      try {
        chrome.downloads.search({ state: "in_progress" }, (mehediList) => shihabResolve(Array.isArray(mehediList) ? mehediList : []));
      } catch (_) {
        shihabResolve([]);
      }
    });
    const shihabScanNow = Date.now();
    for (const mehediItem of mehediExistingDownloads) {
      if (!mehediItem || typeof mehediItem.id !== "number") continue;
      if (shihabIsFreshBrowserLaunch) {
        shihabAddHandledDownloadIdBounded(mehediItem.id);
        continue;
      }
      const shihabItemStartMs = mehediItem.startTime ? Date.parse(mehediItem.startTime) : NaN;
      const mehediIsHistoricalOrInactive =
        mehediItem.state !== "in_progress" ||
        Boolean(mehediItem.paused) ||
        Boolean(mehediItem.error) ||
        (!Number.isNaN(shihabItemStartMs) && (shihabScanNow - shihabItemStartMs) > 6000);
      if (mehediIsHistoricalOrInactive) {
        shihabAddHandledDownloadIdBounded(mehediItem.id);
      }
    }
  } catch (_) {}

  shihabPersistSessionDownloadState();
}

shihabInitialDownloadsSeedPromise = mehediInitializeDownloadSessionGuard(false);

chrome.storage.local.get(["mehediShowVideoPanelPref", "shihabLocalExcludedSites"]).then((shihabStored) => {
  if (shihabStored && typeof shihabStored.mehediShowVideoPanelPref === "boolean") {
    shihabRuntimeState.mehediShowVideoPanel = shihabStored.mehediShowVideoPanelPref;
    shihabRuntimeState.shihabLastStoredShowVideoPanel = shihabStored.mehediShowVideoPanelPref;
  }
  if (shihabStored && Array.isArray(shihabStored.shihabLocalExcludedSites)) {
    for (const mehediHost of shihabStored.shihabLocalExcludedSites) {
      if (mehediHost && typeof mehediHost === "string") {
        shihabRuntimeState.shihabLocalExcludedSites.add(mehediHost);
        if (!shihabRuntimeState.shihabExcludedPatterns.includes(mehediHost)) {
          shihabRuntimeState.shihabExcludedPatterns.push(mehediHost);
        }
      }
    }
    shihabRefreshCompiledExclusionRegexes();
  }
}).catch(() => {});

shihabSyncDesktopConfiguration(true);
shihabCheckLatestReleaseFromGitHubWeb(false).catch(() => {});

chrome.runtime.onInstalled.addListener(() => {
  shihabInitialDownloadsSeedPromise = mehediInitializeDownloadSessionGuard(false);
  mehediInstallContextMenus();
  shihabSyncDesktopConfiguration(true);
  shihabCheckLatestReleaseFromGitHubWeb(false).catch(() => {});
  shihabInjectContentScriptIntoExistingTabs();
});

chrome.runtime.onStartup.addListener(() => {
  shihabInitialDownloadsSeedPromise = mehediInitializeDownloadSessionGuard(true);
  mehediInstallContextMenus();
  shihabSyncDesktopConfiguration(true);
  shihabCheckLatestReleaseFromGitHubWeb(false).catch(() => {});
  shihabInjectContentScriptIntoExistingTabs();
});

chrome.tabs.onCreated.addListener((shihabNewTab) => {
  if (!shihabNewTab || typeof shihabNewTab.id !== "number" || shihabNewTab.id < 0) return;
  const mehediNow = Date.now();
  shihabPruneExpiredGestureMaps(mehediNow);

  const shihabOpenerId = typeof shihabNewTab.openerTabId === "number" ? shihabNewTab.openerTabId : -1;
  const mehediOpenerGestureUntil = shihabOpenerId >= 0
    ? (shihabRuntimeState.mehediTrustedGestureUntilByTab.get(shihabOpenerId) || 0)
    : 0;

  if (
    mehediOpenerGestureUntil > mehediNow ||
    (shihabRuntimeState.mehediHasTrustedClickInSession && (mehediNow - shihabRuntimeState.mehediLastTrustedGestureGlobalMs) < 3500)
  ) {
    // Popup / target="_blank" download tab spawned directly from a user click
    shihabRuntimeState.mehediTrustedGestureUntilByTab.set(shihabNewTab.id, mehediNow + 15000);
    shihabPersistSessionDownloadState();
    return;
  }

  if (mehediNow > shihabRuntimeState.mehediBrowserStartupUntilMs) {
    const shihabInitialUrl = String(shihabNewTab.pendingUrl || shihabNewTab.url || "").toLowerCase();
    if (
      !shihabInitialUrl ||
      shihabInitialUrl === "about:blank" ||
      shihabInitialUrl.includes("://newtab")
    ) {
      shihabRuntimeState.mehediUserCreatedNewTabs.set(shihabNewTab.id, mehediNow);
    }
  }
});

chrome.contextMenus.onClicked.addListener(async (shihabInfo, mehediTab) => {
  const shihabTabUrl = (mehediTab && mehediTab.url) ? mehediTab.url : (shihabInfo.pageUrl || "");
  const mehediTabTitle = (mehediTab && mehediTab.title) ? mehediTab.title : "";

  if (shihabInfo.menuItemId === "shihab_exclude_current_site") {
    try {
      const mehediHost = new URL(shihabTabUrl).hostname.toLowerCase();
      if (mehediHost) {
        shihabRuntimeState.shihabLocalExcludedSites.add(mehediHost);
        if (!shihabRuntimeState.shihabExcludedPatterns.includes(mehediHost)) {
          shihabRuntimeState.shihabExcludedPatterns.push(mehediHost);
          shihabRefreshCompiledExclusionRegexes();
        }
        await chrome.storage.local.set({
          shihabLocalExcludedSites: Array.from(shihabRuntimeState.shihabLocalExcludedSites)
        });
      }
    } catch (_) {}
    return;
  }

  if (shihabInfo.menuItemId === "shihab_download_single_link") {
    const shihabTargetUrl = shihabInfo.linkUrl || shihabInfo.srcUrl || "";
    if (shihabTargetUrl) {
      await shihabDispatchSingleUrlToDesktop({
        shihabUrl: shihabTargetUrl,
        mehediReferrer: shihabTabUrl,
        mehediTabTitle: mehediTabTitle,
        shihabTabId: mehediTab ? mehediTab.id : -1,
        shihabIncognito: Boolean(mehediTab && mehediTab.incognito)
      });
    }
    return;
  }

  if (mehediTab && mehediTab.id >= 0 &&
      (shihabInfo.menuItemId === "mehedi_download_all_links" || shihabInfo.menuItemId === "shihab_download_selected_links")) {
    const mehediSelectionOnly = shihabInfo.menuItemId === "shihab_download_selected_links";
    try {
      const shihabResponse = await chrome.tabs.sendMessage(
        mehediTab.id,
        {
          shihabCmd: "mehedi_collect_page_links",
          mehediSelectionOnly: mehediSelectionOnly
        },
        { frameId: 0 }
      );
      if (shihabResponse && Array.isArray(shihabResponse.shihabLinks) && shihabResponse.shihabLinks.length > 0) {
        const shihabCtxIncog = shihabIsTabIncognito(mehediTab.id, mehediTab.incognito);
        const mehediCookies = await mehediBuildCookieHeaderForUrl(shihabTabUrl, shihabCtxIncog, mehediTab.id);
        const shihabBatchPayload = shihabBuildSafeBatchPayload({
          pageUrl: shihabTabUrl,
          pageTitle: mehediTabTitle,
          cookies: mehediCookies,
          userAgent: navigator.userAgent,
          incognito: Boolean(shihabCtxIncog),
          links: shihabResponse.shihabLinks
        });
        const shihabBatchAck = await mehediCallDesktopBridge("/shihab/capture-batch", "POST", shihabBatchPayload);
        if (shihabBatchAck && shihabBatchAck.ok) {
          shihabKickRelayPollerSoon(90000);
        }
      }
    } catch (_) {}
  }
});

// Intercept Browser Downloads across ALL stages (onCreated, onDeterminingFilename, onChanged)
// so token/redirect URLs (e.g. https://new.direct-dl.lol/d/... -> Content-Disposition: Mirzapur.mkv) are ALWAYS captured automatically!
function shihabWildcardMatchAddress(mehediFullUrl, shihabPatternsList) {
  if (!mehediFullUrl) return false;
  if (shihabPatternsList === shihabRuntimeState.mehediExcludedAddressPatterns) {
    shihabRefreshCompiledExclusionRegexes();
    const shihabPre = shihabRuntimeState.mehediCompiledExcludedAddressRegexes;
    for (let i = 0; i < shihabPre.length; i++) {
      if (shihabPre[i].test(mehediFullUrl)) return true;
    }
    return false;
  }
  if (!Array.isArray(shihabPatternsList) || shihabPatternsList.length === 0) {
    return false;
  }
  const shihabCompiled = shihabCompileWildcardPatterns(shihabPatternsList);
  for (let i = 0; i < shihabCompiled.length; i++) {
    if (shihabCompiled[i].test(mehediFullUrl)) {
      return true;
    }
  }
  return false;
}

async function mehediCheckExplicitUserIntentOnce(mehediDownloadItem, shihabFinalUrl, mehediForceActive, shihabExplicitTabId) {
  if (mehediForceActive) return true;

  const shihabNow = Date.now();
  shihabPruneExpiredGestureMaps(shihabNow);

  const mehediInitialUrl = (mehediDownloadItem && mehediDownloadItem.url) ? mehediDownloadItem.url : "";
  if (
    (mehediInitialUrl && (shihabRuntimeState.mehediTrustedClickedUrls.get(mehediInitialUrl) || 0) > shihabNow) ||
    (shihabFinalUrl && (shihabRuntimeState.mehediTrustedClickedUrls.get(shihabFinalUrl) || 0) > shihabNow)
  ) {
    return true;
  }

  const shihabSourceRec =
    (mehediInitialUrl && shihabRuntimeState.mehediRequestSourceTabByUrl.get(mehediInitialUrl)) ||
    (shihabFinalUrl && shihabRuntimeState.mehediRequestSourceTabByUrl.get(shihabFinalUrl)) ||
    null;
  let mehediKnownTabId =
    shihabSourceRec && (shihabNow - shihabSourceRec.mehediSeenAtMs) < 60000
      ? shihabSourceRec.shihabTabId
      : -1;
  if (mehediKnownTabId < 0 && typeof shihabExplicitTabId === "number" && shihabExplicitTabId >= 0) {
    mehediKnownTabId = shihabExplicitTabId;
  }

  if (mehediKnownTabId >= 0) {
    if ((shihabRuntimeState.mehediTrustedGestureUntilByTab.get(mehediKnownTabId) || 0) > shihabNow) {
      return true;
    }
    if (
      shihabNow > shihabRuntimeState.mehediBrowserStartupUntilMs &&
      !(mehediDownloadItem && mehediDownloadItem.referrer) &&
      shihabRuntimeState.mehediUserCreatedNewTabs.has(mehediKnownTabId)
    ) {
      return true;
    }
    // Request originated from a known tab where the user has NOT clicked (e.g. session-restored or auto-redirect tab)
    return false;
  }

  // Fallback for browser-detached downloads (tabId === -1)
  if (shihabNow <= shihabRuntimeState.mehediBrowserStartupUntilMs && !shihabRuntimeState.mehediHasTrustedClickInSession) {
    return false;
  }

  const shihabReferrer = (mehediDownloadItem && mehediDownloadItem.referrer) ? mehediDownloadItem.referrer : "";
  if (shihabReferrer) {
    try {
      const shihabRefHost = new URL(shihabReferrer).hostname.toLowerCase();
      if (shihabRefHost && (shihabRuntimeState.mehediTrustedGestureByHost.get(shihabRefHost) || 0) > shihabNow) {
        return true;
      }
    } catch (_) {}
    // Allow cross-domain redirect downloads only if the currently active tab has a fresh explicit click
    if (
      !shihabRuntimeState.mehediHasTrustedClickInSession ||
      (shihabNow - shihabRuntimeState.mehediLastTrustedGestureGlobalMs) >= 12000
    ) {
      return false;
    }
  }

  try {
    const mehediActiveTabs = await chrome.tabs.query({ active: true, currentWindow: true });
    const shihabActiveTab = mehediActiveTabs && mehediActiveTabs[0] ? mehediActiveTabs[0] : null;
    if (shihabActiveTab && typeof shihabActiveTab.id === "number") {
      if ((shihabRuntimeState.mehediTrustedGestureUntilByTab.get(shihabActiveTab.id) || 0) > shihabNow) {
        return true;
      }
      const mehediTabUrl = String(shihabActiveTab.pendingUrl || shihabActiveTab.url || "").toLowerCase();
      if (
        shihabNow > shihabRuntimeState.mehediBrowserStartupUntilMs &&
        shihabRuntimeState.mehediUserCreatedNewTabs.has(shihabActiveTab.id) &&
        (shihabActiveTab.pendingUrl === shihabFinalUrl ||
          shihabActiveTab.pendingUrl === mehediInitialUrl ||
          mehediTabUrl === "about:blank" ||
          mehediTabUrl.includes("://newtab"))
      ) {
        return true;
      }
    }
  } catch (_) {}

  return false;
}

async function mehediVerifyDownloadUserIntentWithGrace(mehediDownloadItem, shihabFinalUrl, mehediForceActive, shihabExplicitTabId, shihabSkipGrace) {
  if (await mehediCheckExplicitUserIntentOnce(mehediDownloadItem, shihabFinalUrl, mehediForceActive, shihabExplicitTabId)) {
    return true;
  }
  if (shihabSkipGrace) {
    return false;
  }
  const shihabNow = Date.now();
  const mehediStartMs = (mehediDownloadItem && mehediDownloadItem.startTime) ? Date.parse(mehediDownloadItem.startTime) : NaN;
  // Allow a brief 220ms IPC window when NOT in browser-startup restore in case a waking tab's click message is in flight
  if (
    shihabNow > shihabRuntimeState.mehediBrowserStartupUntilMs &&
    (Number.isNaN(mehediStartMs) || (shihabNow - mehediStartMs) < 3000)
  ) {
    await new Promise((shihabResolve) => setTimeout(shihabResolve, 220));
    return mehediCheckExplicitUserIntentOnce(mehediDownloadItem, shihabFinalUrl, mehediForceActive, shihabExplicitTabId);
  }
  return false;
}

const shihabInterceptPromisesById = new Map();
const shihabLatestDownloadItemsById = new Map();
const shihabCapturedDownloadIds = new Set();
const shihabRecentlyInterceptedUrlsMs = new Map();

function shihabMarkDownloadIdCaptured(mehediDlId) {
  if (typeof mehediDlId !== "number") return;
  shihabCapturedDownloadIds.add(mehediDlId);
  while (shihabCapturedDownloadIds.size > 500) {
    shihabCapturedDownloadIds.delete(shihabCapturedDownloadIds.values().next().value);
  }
}

function shihabMergeDownloadItemSnapshot(mehediCandidate) {
  if (!mehediCandidate || typeof mehediCandidate.id !== "number") return mehediCandidate;
  const shihabId = mehediCandidate.id;
  const shihabPrev = shihabLatestDownloadItemsById.get(shihabId);
  const mehediMerged = shihabPrev
    ? {
        ...shihabPrev,
        ...mehediCandidate,
        filename: mehediCandidate.filename || shihabPrev.filename || "",
        finalUrl: mehediCandidate.finalUrl || shihabPrev.finalUrl || "",
        url: mehediCandidate.url || shihabPrev.url || "",
        mime: mehediCandidate.mime || shihabPrev.mime || "",
        referrer: mehediCandidate.referrer || shihabPrev.referrer || "",
        totalBytes: (mehediCandidate.totalBytes > 0) ? mehediCandidate.totalBytes : (shihabPrev.totalBytes || -1)
      }
    : { ...mehediCandidate };
  shihabLatestDownloadItemsById.set(shihabId, mehediMerged);
  while (shihabLatestDownloadItemsById.size > 150) {
    const shihabOldestKey = shihabLatestDownloadItemsById.keys().next().value;
    shihabLatestDownloadItemsById.delete(shihabOldestKey);
  }
  return mehediMerged;
}

function shihabRecordInterceptedUrl(shihabUrl) {
  if (!shihabUrl || typeof shihabUrl !== "string") return;
  const shihabNow = Date.now();
  shihabRecentlyInterceptedUrlsMs.set(shihabUrl, shihabNow + 5000);
  if (shihabRecentlyInterceptedUrlsMs.size > 120) {
    for (const [mehediK, shihabExp] of shihabRecentlyInterceptedUrlsMs.entries()) {
      if (shihabExp <= shihabNow) shihabRecentlyInterceptedUrlsMs.delete(mehediK);
    }
    while (shihabRecentlyInterceptedUrlsMs.size > 120) {
      shihabRecentlyInterceptedUrlsMs.delete(shihabRecentlyInterceptedUrlsMs.keys().next().value);
    }
  }
}

function shihabWasUrlRecentlyIntercepted(shihabUrl) {
  if (!shihabUrl || typeof shihabUrl !== "string") return false;
  const shihabExp = shihabRecentlyInterceptedUrlsMs.get(shihabUrl) || 0;
  if (shihabExp > Date.now()) return true;
  if (shihabExp > 0) shihabRecentlyInterceptedUrlsMs.delete(shihabUrl);
  return false;
}

function shihabParseResponseHeadersMeta(shihabResponseHeaders) {
  let mehediContentType = "";
  let shihabContentLength = -1;
  let mehediTotalRangeBytes = -1;
  let shihabDispHeader = "";

  if (Array.isArray(shihabResponseHeaders)) {
    for (const mehediHdr of shihabResponseHeaders) {
      const shihabHName = (mehediHdr.name || "").toLowerCase();
      const mehediHVal = mehediHdr.value || "";
      if (shihabHName === "content-type") {
        mehediContentType = mehediHVal.toLowerCase();
      } else if (shihabHName === "content-length") {
        const parsedLen = parseInt(mehediHVal || "-1", 10);
        if (!Number.isNaN(parsedLen)) shihabContentLength = parsedLen;
      } else if (shihabHName === "content-disposition") {
        shihabDispHeader = mehediHVal;
      } else if (shihabHName === "content-range") {
        const shihabRangeSlash = mehediHVal.lastIndexOf("/");
        if (shihabRangeSlash > 0) {
          const mehediTotalParsed = parseInt(mehediHVal.slice(shihabRangeSlash + 1).trim(), 10);
          if (!Number.isNaN(mehediTotalParsed) && mehediTotalParsed > 0) {
            mehediTotalRangeBytes = mehediTotalParsed;
          }
        }
      }
    }
  }

  return {
    mehediContentType,
    shihabContentLength,
    mehediTotalRangeBytes,
    shihabDispHeader,
    mehediHeaderFileName: shihabExtractContentDispositionFileName(shihabDispHeader),
    shihabIsAttachment: /attachment/i.test(shihabDispHeader)
  };
}

function shihabGetActiveModifierOverrides() {
  const shihabNow = Date.now();
  for (const [, shihabBypassUntil] of shihabRuntimeState.mehediAltBypassUntilMsByTab.entries()) {
    if (shihabNow < shihabBypassUntil) {
      return { shihabAltBypass: true, mehediForceActive: false };
    }
  }
  for (const [, shihabForceUntil] of shihabRuntimeState.shihabForceCaptureUntilMsByTab.entries()) {
    if (shihabNow < shihabForceUntil) {
      return { shihabAltBypass: false, mehediForceActive: true };
    }
  }
  return { shihabAltBypass: false, mehediForceActive: false };
}

async function shihabResolveSourceTabId(shihabFinalUrl, shihabReferrer, mehediInitialUrl = "") {
  const shihabNow = Date.now();
  const shihabCandidates = [mehediInitialUrl, shihabFinalUrl];
  for (let i = 0; i < shihabCandidates.length; i++) {
    const rawU = shihabCandidates[i];
    if (!rawU || typeof rawU !== "string") continue;
    const normU = shihabNormalizeObservedNetworkUrl(rawU);
    const rec =
      shihabRuntimeState.mehediRequestSourceTabByUrl.get(rawU) ||
      (normU && normU !== rawU ? shihabRuntimeState.mehediRequestSourceTabByUrl.get(normU) : null) ||
      null;
    if (rec && (shihabNow - rec.mehediSeenAtMs) < 60000 && typeof rec.shihabTabId === "number" && rec.shihabTabId >= 0) {
      return rec.shihabTabId;
    }
  }

  const shihabTargetOrigins = new Set();
  for (const cand of [shihabReferrer, shihabFinalUrl, mehediInitialUrl]) {
    if (!cand || typeof cand !== "string") continue;
    try {
      const parsed = new URL(cand);
      if (parsed.protocol === "http:" || parsed.protocol === "https:") {
        shihabTargetOrigins.add(parsed.origin);
      }
    } catch (_) {}
  }

  if (shihabTargetOrigins.size > 0 && chrome.tabs && typeof chrome.tabs.query === "function") {
    try {
      const mehediActiveTabs = await chrome.tabs.query({ active: true, currentWindow: true });
      const shihabActiveTab = mehediActiveTabs && mehediActiveTabs[0] ? mehediActiveTabs[0] : null;
      if (shihabActiveTab && typeof shihabActiveTab.id === "number" && shihabActiveTab.id >= 0) {
        const shihabTabUrl = shihabActiveTab.url || shihabActiveTab.pendingUrl || "";
        if (shihabTabUrl) {
          try {
            if (shihabTargetOrigins.has(new URL(shihabTabUrl).origin)) {
              return shihabActiveTab.id;
            }
          } catch (_) {}
        }
      }
    } catch (_) {}
  }

  return -1;
}

function shihabEvaluateDownloadCandidate(mehediCandidate) {
  const shihabFinalUrl = mehediCandidate.shihabFinalUrl || "";
  const mehediIsMagnetDl = /^magnet:\?/i.test(shihabFinalUrl);
  let shihabHostname = "magnet";
  if (!mehediIsMagnetDl) {
    try {
      shihabHostname = new URL(shihabFinalUrl).hostname;
    } catch (_) {
      return { shihabOk: false, shihabTerminal: true };
    }
    if (shihabIsServiceWorkerVirtualDownloadUrl(shihabFinalUrl)) {
      return { shihabOk: false, shihabTerminal: true, shihabExt: "", shihabHostname };
    }
  }

  const shihabLeafFilename = mehediCandidate.shihabLeafFilename || "";
  const mehediEffectiveMime = mehediCandidate.mehediEffectiveMime || "";
  const shihabEffectiveTotalBytes = typeof mehediCandidate.shihabEffectiveTotalBytes === "number"
    ? mehediCandidate.shihabEffectiveTotalBytes
    : -1;
  const mehediHasAttachmentHeader = Boolean(mehediCandidate.mehediHasAttachmentHeader);
  const mehediForceActive = Boolean(mehediCandidate.mehediForceActive);

  let shihabExt = mehediIsMagnetDl ? "torrent" : shihabExtractExtensionFromUrlOrName(shihabFinalUrl, shihabLeafFilename);
  if (!shihabExt) {
    if (/application\/x-bittorrent/i.test(mehediEffectiveMime)) {
      shihabExt = "torrent";
    } else {
      shihabExt = mehediInferExtensionFromAttachmentMime(mehediEffectiveMime, mehediHasAttachmentHeader);
    }
  }

  if (!mehediForceActive && !shihabExt) {
    return { shihabOk: false, shihabTerminal: false, shihabExt: "", shihabHostname };
  }

  if (!mehediForceActive) {
    if (!mehediIsMagnetDl && mehediWildcardMatchHost(shihabHostname, shihabRuntimeState.shihabExcludedPatterns)) {
      return { shihabOk: false, shihabTerminal: true, shihabExt, shihabHostname };
    }
    if (shihabWildcardMatchAddress(shihabFinalUrl, shihabRuntimeState.mehediExcludedAddressPatterns)) {
      return { shihabOk: false, shihabTerminal: true, shihabExt, shihabHostname };
    }
    if (shihabExt !== "torrent" && !mehediMatchesConfiguredExtension(shihabExt)) {
      return { shihabOk: false, shihabTerminal: false, shihabExt, shihabHostname };
    }
    if (
      shihabRuntimeState.mehediCaptureMinSizeKb > 0 &&
      shihabEffectiveTotalBytes > 0 &&
      shihabEffectiveTotalBytes < (shihabRuntimeState.mehediCaptureMinSizeKb * 1024)
    ) {
      return { shihabOk: false, shihabTerminal: true, shihabExt, shihabHostname };
    }
  }

  let mehediResolvedFile = shihabLeafFilename;
  if (!mehediResolvedFile && shihabExt && !mehediIsMagnetDl) {
    const shihabDispFromQuery = shihabExtractQueryDispositionFileName(shihabFinalUrl);
    const shihabUrlLeaf = shihabDispFromQuery ||
      (shihabExtractExtensionFromUrlOrName(shihabFinalUrl, "")
        ? decodeURIComponent(new URL(shihabFinalUrl).pathname.split("/").pop() || "")
        : "");
    mehediResolvedFile = shihabUrlLeaf || `${shihabHostname}_download.${shihabExt}`;
  }

  return {
    shihabOk: true,
    shihabTerminal: false,
    shihabExt,
    shihabHostname,
    mehediResolvedFile,
    mehediEffectiveMime,
    shihabEffectiveTotalBytes
  };
}

async function shihabMarkBlankDownloadTabCaptured(shihabTargetUrl, shihabHostname, shihabPreferredTabId) {
  try {
    const shihabCapturedPage = chrome.runtime.getURL("shihab_captured.html") + "?host=" + encodeURIComponent(shihabHostname);
    if (typeof shihabPreferredTabId === "number" && shihabPreferredTabId >= 0) {
      const shihabTab = await chrome.tabs.get(shihabPreferredTabId);
      if (shihabTab && (shihabTab.pendingUrl === shihabTargetUrl || shihabTab.url === shihabTargetUrl || shihabTab.url === "about:blank")) {
        await chrome.tabs.update(shihabTab.id, { url: shihabCapturedPage });
        return;
      }
    }
    const mehediTabs = await chrome.tabs.query({ active: true, currentWindow: true });
    if (mehediTabs && mehediTabs[0] && (mehediTabs[0].pendingUrl === shihabTargetUrl || mehediTabs[0].url === "about:blank")) {
      await chrome.tabs.update(mehediTabs[0].id, { url: shihabCapturedPage });
    }
  } catch (_) {}
}

async function shihabTryInterceptBrowserDownload(mehediDownloadItem) {
  if (!mehediDownloadItem || typeof mehediDownloadItem.id !== "number") {
    return false;
  }
  const shihabDlId = mehediDownloadItem.id;
  shihabMergeDownloadItemSnapshot(mehediDownloadItem);

  // Join any in-flight interception attempt for the same download id (e.g. onDeterminingFilename joining onCreated)
  if (shihabInterceptPromisesById.has(shihabDlId)) {
    return await shihabInterceptPromisesById.get(shihabDlId);
  }

  if (shihabCapturedDownloadIds.has(shihabDlId)) {
    return true;
  }
  if (shihabRuntimeState.shihabHandledDownloadIds.has(shihabDlId)) {
    return false;
  }

  // Never intercept historical, completed, interrupted, paused, or old downloads replayed on browser startup
  if (mehediDownloadItem.state && mehediDownloadItem.state !== "in_progress") {
    shihabMarkDownloadIdHandled(shihabDlId);
    return false;
  }
  if (mehediDownloadItem.paused || mehediDownloadItem.error) {
    shihabMarkDownloadIdHandled(shihabDlId);
    return false;
  }
  const mehediStartMs = mehediDownloadItem.startTime ? Date.parse(mehediDownloadItem.startTime) : NaN;
  if (!Number.isNaN(mehediStartMs) && (Date.now() - mehediStartMs) > 15000) {
    shihabMarkDownloadIdHandled(shihabDlId);
    return false;
  }
  if (mehediDownloadItem.byExtensionId && mehediDownloadItem.byExtensionId === chrome.runtime.id) {
    shihabMarkDownloadIdHandled(shihabDlId);
    return false;
  }

  const shihabInitialFinalUrl = mehediDownloadItem.finalUrl || mehediDownloadItem.url || "";
  // Never intercept or cancel browser-local Service Worker streaming endpoints (e.g. WeTransfer local-bartender, StreamSaver, Proton Drive)
  if (
    shihabIsServiceWorkerVirtualDownloadUrl(shihabInitialFinalUrl) ||
    shihabIsServiceWorkerVirtualDownloadUrl(mehediDownloadItem.url || "")
  ) {
    shihabMarkDownloadIdHandled(shihabDlId);
    return false;
  }
  if (shihabWasUrlRecentlyIntercepted(shihabInitialFinalUrl) || shihabWasUrlRecentlyIntercepted(mehediDownloadItem.url || "")) {
    shihabMarkDownloadIdHandled(shihabDlId);
    try { await chrome.downloads.cancel(shihabDlId); } catch (_) {}
    try { await chrome.downloads.erase({ id: shihabDlId }); } catch (_) {}
    return true;
  }

  const shihabRunIntercept = async () => {
    if (shihabInitialDownloadsSeedPromise) {
      await shihabInitialDownloadsSeedPromise;
      if (shihabCapturedDownloadIds.has(shihabDlId)) {
        return true;
      }
      if (shihabRuntimeState.shihabHandledDownloadIds.has(shihabDlId)) {
        return false;
      }
    }

    const shihabReadFreshestMeta = () => {
      const shihabCur = shihabLatestDownloadItemsById.get(shihabDlId) || mehediDownloadItem;
      const shihabFinalUrl = shihabCur.finalUrl || shihabCur.url || "";
      const mehediHeaderMeta =
        shihabRuntimeState.mehediResponseMetaByUrl.get(shihabFinalUrl) ||
        shihabRuntimeState.mehediResponseMetaByUrl.get(shihabCur.url || "") ||
        null;
      const shihabLeafFilename = shihabCur.filename
        ? String(shihabCur.filename).split(/[\\/]/).pop()
        : ((mehediHeaderMeta && mehediHeaderMeta.shihabHeaderFileName) || "");
      const mehediEffectiveMime = shihabCur.mime || (mehediHeaderMeta && mehediHeaderMeta.mehediContentType) || "";
      const shihabEffectiveTotalBytes = shihabCur.totalBytes > 0
        ? shihabCur.totalBytes
        : ((mehediHeaderMeta && mehediHeaderMeta.shihabContentLength > 0) ? mehediHeaderMeta.shihabContentLength : -1);
      return {
        shihabCur,
        shihabFinalUrl,
        mehediHeaderMeta,
        shihabLeafFilename,
        mehediEffectiveMime,
        shihabEffectiveTotalBytes
      };
    };

    const mehediSnap1 = shihabReadFreshestMeta();
    const mehediIsMagnetDl = /^magnet:\?/i.test(mehediSnap1.shihabFinalUrl);
    if (!/^https?:\/\//i.test(mehediSnap1.shihabFinalUrl) && !/^ftps?:\/\//i.test(mehediSnap1.shihabFinalUrl) && !mehediIsMagnetDl) {
      return false;
    }

    // ALWAYS leave browser-local Service Worker virtual streams untouched (even if Ins is held — external fetch is impossible)
    if (
      shihabIsServiceWorkerVirtualDownloadUrl(mehediSnap1.shihabFinalUrl) ||
      shihabIsServiceWorkerVirtualDownloadUrl(mehediSnap1.shihabCur.url || "")
    ) {
      shihabMarkDownloadIdHandled(shihabDlId);
      return false;
    }

    const shihabMods1 = shihabGetActiveModifierOverrides();
    if (shihabMods1.shihabAltBypass) {
      shihabMarkDownloadIdHandled(shihabDlId);
      return false;
    }
    if (
      !shihabMods1.mehediForceActive &&
      shihabIsLikelyUnobservedSwVirtualDownload(mehediSnap1.shihabCur, mehediSnap1.shihabFinalUrl)
    ) {
      shihabMarkDownloadIdHandled(shihabDlId);
      return false;
    }

    const shihabEarlyEval = shihabEvaluateDownloadCandidate({
      shihabFinalUrl: mehediSnap1.shihabFinalUrl,
      shihabLeafFilename: mehediSnap1.shihabLeafFilename,
      mehediEffectiveMime: mehediSnap1.mehediEffectiveMime,
      shihabEffectiveTotalBytes: mehediSnap1.shihabEffectiveTotalBytes,
      mehediHasAttachmentHeader: Boolean(mehediSnap1.mehediHeaderMeta && mehediSnap1.mehediHeaderMeta.shihabIsAttachment),
      mehediForceActive: shihabMods1.mehediForceActive
    });

    // If extension is still unknown on early onCreated (waiting for filename/MIME in onDeterminingFilename),
    // return false without marking handled so onDeterminingFilename/onChanged can evaluate immediately.
    if (!shihabMods1.mehediForceActive && !shihabEarlyEval.shihabExt) {
      return false;
    }

    // Require explicit user click / download gesture — block all startup session-restore & unsolicited auto-downloads!
    const shihabUserInitiated = await mehediVerifyDownloadUserIntentWithGrace(
      mehediSnap1.shihabCur,
      mehediSnap1.shihabFinalUrl,
      shihabMods1.mehediForceActive,
      -1
    );
    if (!shihabUserInitiated) {
      shihabMarkDownloadIdHandled(shihabDlId);
      return false;
    }

    const mehediPing = await shihabSyncDesktopConfiguration(true);
    if (!mehediPing || !mehediPing.ok || !shihabRuntimeState.shihabIntegrationEnabled) {
      return false;
    }

    // Re-read merged metadata after async waits in case onDeterminingFilename supplied populated filename/MIME
    const mehediSnap2 = shihabReadFreshestMeta();
    if (
      shihabIsServiceWorkerVirtualDownloadUrl(mehediSnap2.shihabFinalUrl) ||
      shihabIsServiceWorkerVirtualDownloadUrl(mehediSnap2.shihabCur.url || "")
    ) {
      shihabMarkDownloadIdHandled(shihabDlId);
      return false;
    }
    const shihabMods2 = shihabGetActiveModifierOverrides();
    if (shihabMods2.shihabAltBypass) {
      shihabMarkDownloadIdHandled(shihabDlId);
      return false;
    }
    if (
      !shihabMods2.mehediForceActive &&
      shihabIsLikelyUnobservedSwVirtualDownload(mehediSnap2.shihabCur, mehediSnap2.shihabFinalUrl)
    ) {
      shihabMarkDownloadIdHandled(shihabDlId);
      return false;
    }
    const shihabFinalEval = shihabEvaluateDownloadCandidate({
      shihabFinalUrl: mehediSnap2.shihabFinalUrl,
      shihabLeafFilename: mehediSnap2.shihabLeafFilename,
      mehediEffectiveMime: mehediSnap2.mehediEffectiveMime,
      shihabEffectiveTotalBytes: mehediSnap2.shihabEffectiveTotalBytes,
      mehediHasAttachmentHeader: Boolean(mehediSnap2.mehediHeaderMeta && mehediSnap2.mehediHeaderMeta.shihabIsAttachment),
      mehediForceActive: shihabMods2.mehediForceActive
    });
    if (!shihabFinalEval.shihabOk) {
      if (shihabFinalEval.shihabTerminal) {
        shihabMarkDownloadIdHandled(shihabDlId);
      }
      return false;
    }

    shihabMarkDownloadIdHandled(shihabDlId);
    shihabRecordInterceptedUrl(mehediSnap2.shihabFinalUrl);

    const shihabResolvedTabId = await shihabResolveSourceTabId(
      mehediSnap2.shihabFinalUrl,
      mehediSnap2.shihabCur.referrer || "",
      mehediSnap2.shihabCur.url || ""
    );
    const mehediTransferRes = await shihabDispatchSingleUrlToDesktopDetailed({
      shihabUrl: mehediSnap2.shihabFinalUrl,
      mehediReferrer: mehediSnap2.shihabCur.referrer || "",
      shihabFileName: shihabFinalEval.mehediResolvedFile,
      mehediMimeType: shihabFinalEval.mehediEffectiveMime,
      shihabFileSize: shihabFinalEval.shihabEffectiveTotalBytes,
      shihabTabId: shihabResolvedTabId,
      shihabIncognito: Boolean(mehediSnap2.shihabCur.incognito)
    });
    const mehediTransferred = Boolean(mehediTransferRes && mehediTransferRes.ok);

    if (mehediTransferred) {
      shihabMarkDownloadIdCaptured(shihabDlId);
      try {
        await chrome.downloads.cancel(shihabDlId);
      } catch (_) {}
      try {
        await chrome.downloads.erase({ id: shihabDlId });
      } catch (_) {}
      await shihabMarkBlankDownloadTabCaptured(mehediSnap2.shihabFinalUrl, shihabFinalEval.shihabHostname, shihabResolvedTabId);
      return true;
    }

    shihabCapturedDownloadIds.delete(shihabDlId);
    shihabRuntimeState.shihabHandledDownloadIds.delete(shihabDlId);
    shihabRecentlyInterceptedUrlsMs.delete(mehediSnap2.shihabFinalUrl);
    return false;
  };

  shihabRuntimeState.mehediInterceptingDownloadIds.add(shihabDlId);
  const shihabWorkPromise = (async () => {
    try {
      return await shihabRunIntercept();
    } finally {
      shihabRuntimeState.mehediInterceptingDownloadIds.delete(shihabDlId);
      shihabInterceptPromisesById.delete(shihabDlId);
      shihabLatestDownloadItemsById.delete(shihabDlId);
    }
  })();
  shihabInterceptPromisesById.set(shihabDlId, shihabWorkPromise);
  return await shihabWorkPromise;
}

chrome.downloads.onCreated.addListener((mehediDownloadItem) => {
  shihabTryInterceptBrowserDownload(mehediDownloadItem).catch(() => {});
});

if (chrome.downloads && chrome.downloads.onDeterminingFilename) {
  chrome.downloads.onDeterminingFilename.addListener((mehediDownloadItem, shihabSuggest) => {
    // Hold Chromium's filename/Save-As pipeline asynchronously (`return true`) until MDM finishes deciding;
    // when MDM captures it we cancel & erase BEFORE `suggest()`, completely suppressing Brave/Chrome/Edge Save-As pop-ups!
    let shihabSuggestSettled = false;
    let shihabSafetyTimer = null;
    const shihabCallSuggestOnce = () => {
      if (shihabSuggestSettled) return;
      shihabSuggestSettled = true;
      if (shihabSafetyTimer) {
        clearTimeout(shihabSafetyTimer);
        shihabSafetyTimer = null;
      }
      try {
        shihabSuggest();
      } catch (_) {}
    };

    shihabSafetyTimer = setTimeout(shihabCallSuggestOnce, 5000);

    (async () => {
      let shihabIntercepted = false;
      try {
        shihabIntercepted = await shihabTryInterceptBrowserDownload(mehediDownloadItem);
      } catch (_) {
        shihabIntercepted = false;
      }

      if (shihabIntercepted) {
        shihabSuggestSettled = true;
        if (shihabSafetyTimer) {
          clearTimeout(shihabSafetyTimer);
          shihabSafetyTimer = null;
        }
        if (mehediDownloadItem && typeof mehediDownloadItem.id === "number") {
          try { await chrome.downloads.cancel(mehediDownloadItem.id); } catch (_) {}
          try { await chrome.downloads.erase({ id: mehediDownloadItem.id }); } catch (_) {}
        }
        return;
      }

      shihabCallSuggestOnce();
    })();

    return true;
  });
}

chrome.downloads.onChanged.addListener((shihabDelta) => {
  if (!shihabDelta || typeof shihabDelta.id !== "number") return;
  if (shihabDelta.state && shihabDelta.state.current && shihabDelta.state.current !== "in_progress") {
    shihabMarkDownloadIdHandled(shihabDelta.id);
    return;
  }
  if (!shihabDelta.filename && !shihabDelta.mime && !shihabDelta.finalUrl) return;
  if (shihabRuntimeState.shihabHandledDownloadIds.has(shihabDelta.id)) return;
  chrome.downloads.search({ id: shihabDelta.id }, (mehediItems) => {
    if (Array.isArray(mehediItems) && mehediItems[0]) {
      shihabTryInterceptBrowserDownload(mehediItems[0]).catch(() => {});
    }
  });
});

if (chrome.alarms) {
  try {
    const shihabEnsureAlarm = (shihabName, mehediInfo, shihabMinPeriod) => {
      try {
        chrome.alarms.get(shihabName, (shihabExisting) => {
          void chrome.runtime.lastError;
          if (!shihabExisting || (shihabMinPeriod && Number(shihabExisting.periodInMinutes || 0) < shihabMinPeriod)) {
            try {
              chrome.alarms.create(shihabName, mehediInfo);
            } catch (_) {}
          }
        });
      } catch (_) {}
    };
    shihabEnsureAlarm("shihab_bridge_keepalive", { periodInMinutes: 5 }, 5);
    shihabEnsureAlarm("shihab_update_check", { delayInMinutes: 1, periodInMinutes: 360 }, 0);
    chrome.alarms.onAlarm.addListener((mehediAlarm) => {
      if (mehediAlarm && mehediAlarm.name === "shihab_bridge_keepalive") {
        shihabSyncDesktopConfiguration(false).catch(() => {});
      } else if (mehediAlarm && mehediAlarm.name === "shihab_update_check") {
        shihabCheckLatestReleaseFromGitHubWeb(false).catch(() => {});
      }
    });
  } catch (_) {}
}

// Capture outgoing POST form bodies (bounded <= 16 KB, max 30 entries, 60s TTL, skipping sensitive fields!) for form-POST download endpoints
try {
  chrome.webRequest.onBeforeRequest.addListener(
    (shihabReq) => {
      if (!shihabReq || shihabReq.method !== "POST" || !shihabReq.url || !shihabReq.url.startsWith("http") || !shihabReq.requestBody) {
        return;
      }
      let mehediEncodedBody = "";
      if (shihabReq.requestBody.formData && typeof shihabReq.requestBody.formData === "object") {
        const shihabEntries = Object.entries(shihabReq.requestBody.formData);
        for (let i = 0; i < shihabEntries.length; i++) {
          if (SHIHAB_SENSITIVE_POST_KEY_RX.test(shihabEntries[i][0])) {
            return;
          }
        }
        const shihabParams = new URLSearchParams();
        for (let i = 0; i < shihabEntries.length; i++) {
          const [mehediKey, shihabVals] = shihabEntries[i];
          if (Array.isArray(shihabVals)) {
            for (const mehediVal of shihabVals) {
              if (typeof mehediVal === "string") shihabParams.append(mehediKey, mehediVal);
            }
          }
        }
        mehediEncodedBody = shihabParams.toString();
      }
      if (mehediEncodedBody && mehediEncodedBody.length <= 16384) {
        const shihabNow = Date.now();
        // Prune expired (>60s) entries on insert
        for (const [mehediOldK, shihabOldRec] of shihabRuntimeState.shihabPostBodyByUrl.entries()) {
          if (!shihabOldRec || (shihabNow - shihabOldRec.mehediSeenAtMs) >= 60000) {
            shihabRuntimeState.shihabPostBodyByUrl.delete(mehediOldK);
          }
        }
        const shihabPostIncog = shihabIsTabIncognito(shihabReq.tabId, typeof shihabReq.incognito === "boolean" ? shihabReq.incognito : undefined);
        shihabRuntimeState.shihabPostBodyByUrl.set(shihabScopedCacheKey(shihabReq.url, shihabPostIncog), {
          shihabBody: mehediEncodedBody,
          mehediSeenAtMs: shihabNow
        });
        while (shihabRuntimeState.shihabPostBodyByUrl.size > 30) {
          const shihabFirstPost = shihabRuntimeState.shihabPostBodyByUrl.keys().next().value;
          shihabRuntimeState.shihabPostBodyByUrl.delete(shihabFirstPost);
        }
      }
    },
    { urls: ["<all_urls>"], types: ["main_frame", "sub_frame", "other"] },
    ["requestBody"]
  );
} catch (_) {}

function shihabAddWebRequestListenerSafely(shihabEvent, shihabListener, shihabFilter, shihabSpecs) {
  if (!shihabEvent || typeof shihabEvent.addListener !== "function") return false;
  try {
    if (Array.isArray(shihabSpecs) && shihabSpecs.length > 0) {
      shihabEvent.addListener(shihabListener, shihabFilter, shihabSpecs);
    } else {
      shihabEvent.addListener(shihabListener, shihabFilter);
    }
    return true;
  } catch (_) {
    try {
      const shihabFallbackSpecs = Array.isArray(shihabSpecs)
        ? shihabSpecs.filter((mehediSpec) => mehediSpec !== "extraHeaders")
        : [];
      if (shihabFallbackSpecs.length > 0) {
        shihabEvent.addListener(shihabListener, shihabFilter, shihabFallbackSpecs);
      } else {
        shihabEvent.addListener(shihabListener, shihabFilter);
      }
      return true;
    } catch (_) {
      return false;
    }
  }
}

// Capture exact Origin / Referer / Cookie usage on outgoing media/API requests without letting images/CSS evict media headers!
shihabAddWebRequestListenerSafely(
  chrome.webRequest.onBeforeSendHeaders,
  (mehediReqDetails) => {
    if (!mehediReqDetails || mehediReqDetails.tabId < 0 || !mehediReqDetails.url || !mehediReqDetails.url.startsWith("http")) {
      return;
    }
    if (mehediReqDetails.type === "main_frame") {
      shihabRuntimeState.shihabLastMainUrlByTab.set(mehediReqDetails.tabId, mehediReqDetails.url.split("#")[0]);
    }
    shihabRuntimeState.mehediRequestSourceTabByUrl.set(mehediReqDetails.url, {
      shihabTabId: mehediReqDetails.tabId,
      mehediSeenAtMs: Date.now()
    });
    if (shihabRuntimeState.mehediRequestSourceTabByUrl.size > 500) {
      const mehediOldestReqUrl = shihabRuntimeState.mehediRequestSourceTabByUrl.keys().next().value;
      shihabRuntimeState.mehediRequestSourceTabByUrl.delete(mehediOldestReqUrl);
    }

    const shihabNorm = shihabNormalizeMediaStreamUrl(mehediReqDetails.url).shihabCleanUrl;
    shihabRecordObservedWebRequestUrl(mehediReqDetails.tabId, mehediReqDetails.url, shihabNorm);

    let mehediOrigin = "";
    let shihabReferer = "";
    let mehediHadCookie = false;

    if (Array.isArray(mehediReqDetails.requestHeaders)) {
      for (const shihabHdr of mehediReqDetails.requestHeaders) {
        const mehediName = (shihabHdr.name || "").toLowerCase();
        if (mehediName === "origin") mehediOrigin = shihabHdr.value || "";
        else if (mehediName === "referer") shihabReferer = shihabHdr.value || "";
        else if (mehediName === "cookie" && shihabHdr.value) mehediHadCookie = true;
      }
    }

    const shihabHdrIncog = shihabIsTabIncognito(mehediReqDetails.tabId, typeof mehediReqDetails.incognito === "boolean" ? mehediReqDetails.incognito : undefined);
    shihabRuntimeState.shihabRequestHeadersByUrl.set(shihabScopedCacheKey(shihabNorm, shihabHdrIncog), {
      shihabOrigin: mehediOrigin,
      mehediReferer: shihabReferer,
      shihabHadCookie: mehediHadCookie
    });
    if (shihabRuntimeState.shihabRequestHeadersByUrl.size > 600) {
      const shihabFirst = shihabRuntimeState.shihabRequestHeadersByUrl.keys().next().value;
      shihabRuntimeState.shihabRequestHeadersByUrl.delete(shihabFirst);
    }
  },
  { urls: ["<all_urls>"], types: ["main_frame", "sub_frame", "media", "xmlhttprequest", "object", "other"] },
  ["requestHeaders", "extraHeaders"]
);

// Sniff unencrypted HTTP/HTTPS media streams per tab (filtered types, no extraHeaders, fast MIME reject, single-pass URL parse!)
if (shihabAddWebRequestListenerSafely(
  chrome.webRequest.onHeadersReceived,
  (shihabDetails) => {
    if (!shihabDetails || !shihabDetails.url || !shihabDetails.url.startsWith("http")) {
      return;
    }
    shihabRecordObservedNetworkResponseUrl(shihabDetails.url);

    const mehediHdrMeta = shihabParseResponseHeadersMeta(shihabDetails.responseHeaders);
    const mehediContentType = mehediHdrMeta.mehediContentType;
    const shihabContentLength = mehediHdrMeta.shihabContentLength;
    const mehediTotalRangeBytes = mehediHdrMeta.mehediTotalRangeBytes;
    const mehediHeaderFileName = mehediHdrMeta.mehediHeaderFileName;
    const shihabIsAttachment = mehediHdrMeta.shihabIsAttachment;

    // Cache Content-Disposition filenames & attachment MIME types even when tabId === -1 (browser download stream)
    if (mehediHeaderFileName || shihabIsAttachment || mehediContentType.includes("matroska") || mehediContentType.includes("octet-stream")) {
      shihabRuntimeState.mehediResponseMetaByUrl.set(shihabDetails.url, {
        shihabHeaderFileName: mehediHeaderFileName,
        mehediContentType: mehediContentType,
        shihabContentLength: shihabContentLength,
        shihabIsAttachment: shihabIsAttachment
      });
      if (shihabRuntimeState.mehediResponseMetaByUrl.size > 300) {
        const mehediFirstUrl = shihabRuntimeState.mehediResponseMetaByUrl.keys().next().value;
        shihabRuntimeState.mehediResponseMetaByUrl.delete(mehediFirstUrl);
      }
    }

    if (shihabDetails.tabId < 0) {
      return;
    }
    if (shihabDetails.method && shihabDetails.method.toUpperCase() !== "GET") {
      return;
    }
    if (typeof shihabDetails.statusCode === "number" && (shihabDetails.statusCode < 200 || shihabDetails.statusCode >= 300)) {
      return;
    }

    // Fast-reject non-media document/script/style/json/image/font responses BEFORE calling new URL()!
    if (!shihabIsAttachment && mehediContentType) {
      const shihabSemiIdx = mehediContentType.indexOf(";");
      const mehediMimeBase = shihabSemiIdx >= 0 ? mehediContentType.slice(0, shihabSemiIdx).trim() : mehediContentType.trim();
      if (
        SHIHAB_FAST_REJECT_MIMES.has(mehediMimeBase) ||
        mehediMimeBase.startsWith("image/") ||
        mehediMimeBase.startsWith("font/")
      ) {
        return;
      }
    }

    // Single-pass URL parsing: parse new URL(shihabDetails.url) ONCE and reuse across all checks!
    let mehediParsedUrl = null;
    try {
      mehediParsedUrl = new URL(shihabDetails.url);
    } catch (_) {
      return;
    }

    if (shihabIsPoisonedYouTubeWebParsedUrl(mehediParsedUrl)) {
      return;
    }
    if (mehediParsedUrl.searchParams.get("ump") === "1" || mehediParsedUrl.searchParams.get("sabr") === "1") {
      return;
    }
    const shihabQueryMime = (mehediParsedUrl.searchParams.get("mime") || mehediParsedUrl.searchParams.get("mime_type") || "").toLowerCase().replace("_", "/");
    const mehediEffectiveMime = (mehediContentType.startsWith("video/") || mehediContentType.startsWith("audio/"))
      ? mehediContentType
      : shihabQueryMime;

    const mehediNormalized = shihabNormalizeMediaStreamParsedUrl(mehediParsedUrl);
    const shihabEffectiveUrl = mehediNormalized.shihabCleanUrl;
    shihabRecordObservedWebRequestUrl(shihabDetails.tabId, shihabDetails.url, shihabEffectiveUrl);

    const shihabUrlMeta = mehediInspectParsedUrlMetadata(mehediParsedUrl);
    const mehediKnownExt = shihabUrlMeta.shihabExtOverride || shihabExtractKnownMediaExtensionFromParsedUrl(mehediParsedUrl, mehediHeaderFileName);

    const shihabIsHls =
      mehediKnownExt === "m3u8" ||
      mehediContentType.includes("mpegurl") ||
      mehediContentType.includes("vnd.apple.mpegurl") ||
      (mehediKnownExt === "m3u" && (mehediContentType.includes("mpegurl") || mehediContentType.includes("text/plain")));

    const mehediIsDirectMedia =
      SHIHAB_DIRECT_MEDIA_EXTS.has(mehediKnownExt) ||
      mehediEffectiveMime.startsWith("video/") ||
      mehediEffectiveMime.startsWith("audio/") ||
      (shihabDetails.type === "media" && (!mehediContentType || mehediContentType.includes("octet-stream") || mehediContentType.includes("binary")));

    if (
      mehediContentType.includes("mp2t") ||
      mehediContentType.includes("vnd.yt-ump") ||
      /\.(m4s|ts|cmfv|cmfa|vtt|srt)(\?|#|$)/i.test(shihabEffectiveUrl) ||
      /(?:\/seg(?:ment)?[-_]?\d+|\/chunk[-_]?\d+|\/frag[-_]?\d+)\.(?:m4s|mp4|ts|cmfv|cmfa)(\?|#|$)/i.test(shihabEffectiveUrl) ||
      (/licdn\.com\/playlist\/vid\//i.test(shihabEffectiveUrl) && /(?:thumbnail|poster|sprite)/i.test(shihabEffectiveUrl))
    ) {
      return;
    }
    if (!shihabIsHls && !mehediIsDirectMedia) {
      return;
    }

    const shihabKnownFullSize = mehediTotalRangeBytes > 0
      ? mehediTotalRangeBytes
      : (shihabUrlMeta.shihabClenBytes > 0 ? shihabUrlMeta.shihabClenBytes : shihabContentLength);

    const mehediIsAudioCandidate =
      shihabUrlMeta.mehediTrackRole === "audio" ||
      (mehediEffectiveMime || mehediContentType).startsWith("audio/") ||
      SHIHAB_AUDIO_CANDIDATE_EXTS.has(mehediKnownExt);

    // Allow companion DASH audio tracks >= 40 KB and short direct video/* / <video> / fbcdn video clips >= 64 KB
    // (Respect desktop mdm.exe default MehediMinVideoSizeKb = 300 so default settings don't drop short feed clips!)
    const shihabMinKb = shihabRuntimeState.shihabMinVideoSizeKb;
    const shihabConfiguredMinBytes = shihabMinKb <= 0 ? 0 : Math.max(40 * 1024, shihabMinKb * 1024);
    const shihabIsConfirmedVideoReq =
      shihabDetails.type === "media" ||
      mehediEffectiveMime.startsWith("video/") ||
      shihabUrlMeta.mehediTrackRole === "video_only" ||
      shihabUrlMeta.mehediTrackRole === "progressive";
    const shihabMinThresholdBytes = shihabMinKb <= 0
      ? 0
      : (mehediIsAudioCandidate
          ? (40 * 1024)
          : (shihabIsConfirmedVideoReq && shihabMinKb <= 300
              ? (64 * 1024)
              : shihabConfiguredMinBytes));

    const shihabIsUnmeasuredSlice =
      (mehediNormalized.mehediWasSliced || shihabDetails.statusCode === 206) &&
      mehediTotalRangeBytes <= 0 &&
      shihabUrlMeta.shihabClenBytes <= 0;
    if (!shihabIsHls && !shihabIsUnmeasuredSlice && shihabKnownFullSize > 0 && shihabKnownFullSize < shihabMinThresholdBytes) {
      return;
    }

    const shihabFrameId = typeof shihabDetails.frameId === "number" ? shihabDetails.frameId : 0;
    const mehediFallbackReferer = shihabDetails.documentUrl || shihabDetails.originUrl || "";
    const shihabFinalExt = shihabIsHls
      ? "m3u8"
      : (mehediKnownExt || (mehediIsAudioCandidate ? "m4a" : (mehediEffectiveMime.includes("webm") ? "webm" : "mp4")));

    shihabUpsertTabStreamRecord(shihabDetails.tabId, {
      shihabStreamUrl: shihabEffectiveUrl,
      mehediMimeType: shihabIsHls ? "application/vnd.apple.mpegurl" : (mehediEffectiveMime || mehediContentType),
      shihabExt: shihabFinalExt,
      shihabSizeBytes: shihabIsUnmeasuredSlice ? -1 : shihabKnownFullSize,
      shihabExactSizeKnown: mehediTotalRangeBytes > 0 || shihabUrlMeta.shihabClenBytes > 0,
      mehediTrackRole: shihabUrlMeta.mehediTrackRole || (mehediIsAudioCandidate ? "audio" : ""),
      shihabResolution: shihabUrlMeta.shihabResolution || "",
      shihabGroupKey: shihabUrlMeta.mehediGroupKey || "",
      shihabFrameId: shihabFrameId,
      mehediCapturedReferer: mehediFallbackReferer
    });

    shihabPushUpdatedStreamsToTab(shihabDetails.tabId);
  },
  { urls: ["<all_urls>"], types: ["main_frame", "sub_frame", "media", "xmlhttprequest", "object", "other"] },
  ["responseHeaders"]
)) {
  shihabWebRequestHeadersListenerActive = true;
}

if (chrome.webRequest && chrome.webRequest.onResponseStarted) {
  if (shihabAddWebRequestListenerSafely(
    chrome.webRequest.onResponseStarted,
    (shihabDetails) => {
      if (!shihabDetails || !shihabDetails.url || !shihabDetails.url.startsWith("http")) {
        return;
      }
      shihabRecordObservedNetworkResponseUrl(shihabDetails.url);
    },
    { urls: ["<all_urls>"], types: ["main_frame", "sub_frame", "other"] }
  )) {
    shihabWebRequestHeadersListenerActive = true;
  }
}

// Firefox / Gecko browsers lack `downloads.onDeterminingFilename`: intercept download responses cleanly in
// `webRequest.onHeadersReceived` BEFORE the browser shows its "Save As" / "What should Firefox do?" prompt!
if (!(chrome.downloads && chrome.downloads.onDeterminingFilename) && chrome.webRequest && chrome.webRequest.onHeadersReceived) {
  shihabAddWebRequestListenerSafely(
    chrome.webRequest.onHeadersReceived,
    (shihabDetails) => {
      if (!shihabRuntimeState.shihabIntegrationEnabled) {
        return {};
      }
      if (
        !shihabRuntimeState.mehediDesktopOnline &&
        shihabRuntimeState.shihabLastConfigSyncMs > 0 &&
        (Date.now() - shihabRuntimeState.shihabLastConfigSyncMs) < 10000
      ) {
        return {};
      }
      if (!shihabDetails || !shihabDetails.url || !shihabDetails.url.startsWith("http")) {
        return {};
      }
      if (shihabDetails.method && shihabDetails.method.toUpperCase() !== "GET") {
        return {};
      }
      if (typeof shihabDetails.statusCode === "number" && (shihabDetails.statusCode < 200 || shihabDetails.statusCode >= 300)) {
        return {};
      }
      if (shihabIsServiceWorkerVirtualDownloadUrl(shihabDetails.url)) {
        return {};
      }
      if (shihabWasUrlRecentlyIntercepted(shihabDetails.url)) {
        return { cancel: true };
      }

      const mehediHdrMeta = shihabParseResponseHeadersMeta(shihabDetails.responseHeaders);
      const shihabMimeBase = String(mehediHdrMeta.mehediContentType || "").split(";")[0].trim().toLowerCase();
      const mehediIsDocOrAsset =
        shihabMimeBase === "text/html" ||
        shihabMimeBase === "application/xhtml+xml" ||
        shihabMimeBase === "text/css" ||
        shihabMimeBase === "application/javascript" ||
        shihabMimeBase === "text/javascript" ||
        shihabMimeBase === "application/json" ||
        shihabMimeBase === "application/xml" ||
        shihabMimeBase === "text/xml" ||
        (shihabMimeBase.startsWith("image/") && !mehediHdrMeta.shihabIsAttachment);

      if (mehediIsDocOrAsset && !mehediHdrMeta.shihabIsAttachment) {
        return {};
      }

      const shihabMods = shihabGetActiveModifierOverrides();
      if (shihabMods.shihabAltBypass) {
        return {};
      }

      const shihabKnownBytes = mehediHdrMeta.mehediTotalRangeBytes > 0
        ? mehediHdrMeta.mehediTotalRangeBytes
        : mehediHdrMeta.shihabContentLength;

      const shihabEval = shihabEvaluateDownloadCandidate({
        shihabFinalUrl: shihabDetails.url,
        shihabLeafFilename: mehediHdrMeta.mehediHeaderFileName,
        mehediEffectiveMime: shihabMimeBase,
        shihabEffectiveTotalBytes: shihabKnownBytes,
        mehediHasAttachmentHeader: mehediHdrMeta.shihabIsAttachment,
        mehediForceActive: shihabMods.mehediForceActive
      });

      const shihabIsClearDownloadSignal =
        mehediHdrMeta.shihabIsAttachment ||
        shihabMimeBase === "application/octet-stream" ||
        shihabMimeBase === "application/x-bittorrent" ||
        Boolean(shihabEval.shihabExt);
      if (!shihabEval.shihabOk || !shihabIsClearDownloadSignal) {
        return {};
      }

      const shihabSkipGraceSleep = !mehediHdrMeta.shihabIsAttachment && !shihabRuntimeState.shihabCaptureOpenedFiles;

      return (async () => {
        try {
          if (shihabInitialDownloadsSeedPromise) {
            await shihabInitialDownloadsSeedPromise;
          }
          const shihabSyntheticItem = {
            url: shihabDetails.url,
            referrer: shihabDetails.originUrl || shihabDetails.documentUrl || shihabDetails.initiator || "",
            startTime: new Date().toISOString()
          };
          const shihabUserInitiated = await mehediVerifyDownloadUserIntentWithGrace(
            shihabSyntheticItem,
            shihabDetails.url,
            shihabMods.mehediForceActive,
            typeof shihabDetails.tabId === "number" ? shihabDetails.tabId : -1,
            shihabSkipGraceSleep
          );
          if (!shihabUserInitiated) {
            return {};
          }

          const mehediPing = await shihabSyncDesktopConfiguration(true);
          if (!mehediPing || !mehediPing.ok || !shihabRuntimeState.shihabIntegrationEnabled) {
            return {};
          }

          // Re-check exclusions/thresholds after config sync
          const shihabRefreshedEval = shihabEvaluateDownloadCandidate({
            shihabFinalUrl: shihabDetails.url,
            shihabLeafFilename: mehediHdrMeta.mehediHeaderFileName,
            mehediEffectiveMime: shihabMimeBase,
            shihabEffectiveTotalBytes: shihabKnownBytes,
            mehediHasAttachmentHeader: mehediHdrMeta.shihabIsAttachment,
            mehediForceActive: shihabMods.mehediForceActive
          });
          if (!shihabRefreshedEval.shihabOk) {
            return {};
          }

          shihabRecordInterceptedUrl(shihabDetails.url);
          const shihabFxTabId = typeof shihabDetails.tabId === "number" ? shihabDetails.tabId : -1;
          const mehediTransferRes = await shihabDispatchSingleUrlToDesktopDetailed({
            shihabUrl: shihabDetails.url,
            mehediReferrer: shihabSyntheticItem.referrer,
            shihabFileName: shihabRefreshedEval.mehediResolvedFile,
            mehediMimeType: shihabMimeBase,
            shihabFileSize: shihabKnownBytes,
            shihabTabId: shihabFxTabId,
            shihabIncognito: Boolean(shihabDetails.incognito)
          });
          const mehediTransferred = Boolean(mehediTransferRes && mehediTransferRes.ok);

          if (mehediTransferred) {
            if (shihabDetails.type === "main_frame") {
              await shihabMarkBlankDownloadTabCaptured(
                shihabDetails.url,
                shihabRefreshedEval.shihabHostname,
                typeof shihabDetails.tabId === "number" ? shihabDetails.tabId : -1
              );
            }
            return { cancel: true };
          }
          shihabRecentlyInterceptedUrlsMs.delete(shihabDetails.url);
        } catch (_) {}
        return {};
      })();
    },
    { urls: ["<all_urls>"], types: ["main_frame", "sub_frame"] },
    ["responseHeaders", "blocking"]
  );
}

// Clear stale tab streams on full top-level document navigation/reload so prior sites (e.g. YouTube/FB/IG) never pollute new pages!
if (chrome.tabs && chrome.tabs.onUpdated) {
  chrome.tabs.onUpdated.addListener((shihabTabId, mehediChangeInfo, shihabTabObj) => {
    if (typeof shihabTabId !== "number" || shihabTabId < 0 || !mehediChangeInfo) return;
    if (shihabTabObj && shihabTabObj.incognito) {
      shihabRuntimeState.shihabIncognitoTabIds.add(shihabTabId);
    }
    if (mehediChangeInfo.status === "loading") {
      // Clear cached push signature on ANY document load (including same-URL F5 reload!) so the new content script always receives streams
      shihabLastPushedSigByTab.delete(shihabTabId);
      const shihabCandUrl =
        (typeof mehediChangeInfo.url === "string" && mehediChangeInfo.url) ||
        (shihabTabObj && typeof shihabTabObj.url === "string" && shihabTabObj.url) ||
        "";
      if (!/^https?:\/\//i.test(shihabCandUrl)) return;
      const shihabPrevUrl = shihabRuntimeState.shihabLastMainUrlByTab.get(shihabTabId) || "";
      const mehediNextNorm = shihabCandUrl.split("#")[0];
      const shihabExistingList = shihabRuntimeState.mehediDetectedStreamsByTab.get(shihabTabId) || [];
      const mehediOldestStreamMs = shihabExistingList.length > 0
        ? Math.min(...shihabExistingList.map((r) => (r && r.shihabDetectedAt) || 0))
        : 0;
      const shihabHasPriorPageStreams = shihabExistingList.length > 0 && (Date.now() - mehediOldestStreamMs) > 1500;
      shihabRuntimeState.shihabLastMainUrlByTab.set(shihabTabId, mehediNextNorm);
      if ((shihabPrevUrl && shihabPrevUrl !== mehediNextNorm) || (!shihabPrevUrl && shihabHasPriorPageStreams)) {
        if (!shihabHydrationCompleted) {
          shihabInvalidatedDuringHydrateTabIds.add(shihabTabId);
        }
        const shihabHadStreams = shihabExistingList.length > 0;
        shihabRuntimeState.mehediDetectedStreamsByTab.delete(shihabTabId);
        shihabRuntimeState.shihabExpandedHlsUrlsByTab.delete(shihabTabId);
        shihabRuntimeState.shihabWebRequestObservedUrlsByTab.delete(shihabTabId);
        shihabRuntimeState.shihabActiveMediaFrameIdsByTab.delete(shihabTabId);
        shihabRuntimeState.shihabCaptionCacheByTab.delete(shihabTabId);
        shihabClearQueuedProbesForTab(shihabTabId);
        shihabClearTabPushState(shihabTabId, false);
        try {
          chrome.action.setBadgeText({ tabId: shihabTabId, text: "" });
        } catch (_) {}
        if (shihabHadStreams) {
          shihabSchedulePersistTabStreams();
        }
      }
    }
  });
}

chrome.tabs.onRemoved.addListener((shihabTabId) => {
  if (!shihabHydrationCompleted) {
    shihabInvalidatedDuringHydrateTabIds.add(shihabTabId);
  }
  const shihabHadStreams = shihabRuntimeState.mehediDetectedStreamsByTab.has(shihabTabId);
  shihabRuntimeState.mehediDetectedStreamsByTab.delete(shihabTabId);
  shihabRuntimeState.shihabExpandedHlsUrlsByTab.delete(shihabTabId);
  shihabRuntimeState.shihabWebRequestObservedUrlsByTab.delete(shihabTabId);
  shihabRuntimeState.shihabActiveMediaFrameIdsByTab.delete(shihabTabId);
  shihabRuntimeState.shihabCaptionCacheByTab.delete(shihabTabId);
  shihabClearQueuedProbesForTab(shihabTabId);
  shihabRuntimeState.shihabLastMainUrlByTab.delete(shihabTabId);
  shihabClearTabPushState(shihabTabId, true);
  shihabRuntimeState.mehediAltBypassUntilMsByTab.delete(shihabTabId);
  shihabRuntimeState.shihabForceCaptureUntilMsByTab.delete(shihabTabId);
  shihabRuntimeState.mehediTrustedGestureUntilByTab.delete(shihabTabId);
  shihabRuntimeState.mehediUserCreatedNewTabs.delete(shihabTabId);
  shihabRuntimeState.shihabIncognitoTabIds.delete(shihabTabId);
  if (shihabHadStreams) {
    shihabSchedulePersistTabStreams();
  }
});

function shihabNormalizeVersion(rawVer) {
  let s = String(rawVer || "").trim().replace(/^[vV]+/, "");
  const plusIdx = s.indexOf("+");
  if (plusIdx >= 0) s = s.slice(0, plusIdx);
  return s || "0.0.0";
}

function shihabCompareVersions(verA, verB) {
  const normA = shihabNormalizeVersion(verA);
  const normB = shihabNormalizeVersion(verB);
  const [coreA, preA = ""] = normA.split("-", 2);
  const [coreB, preB = ""] = normB.split("-", 2);
  const partsA = coreA.split(".");
  const partsB = coreB.split(".");
  const maxLen = Math.max(3, partsA.length, partsB.length);
  for (let i = 0; i < maxLen; i++) {
    const nA = Number.parseInt(partsA[i] || "0", 10) || 0;
    const nB = Number.parseInt(partsB[i] || "0", 10) || 0;
    if (nA !== nB) return nA > nB ? 1 : -1;
  }
  if (!preA && !preB) return 0;
  if (!preA && preB) return 1;
  if (preA && !preB) return -1;
  return preA.localeCompare(preB);
}

function shihabPersistStoredUpdateState() {
  try {
    chrome.storage.local.set({ [SHIHAB_UPDATE_STORAGE_KEY]: shihabRuntimeState.shihabUpdateState }).catch(() => {});
  } catch (_) {}
}

function shihabComputeEffectiveUpdateNotice(desktopPing) {
  const manifestVer = (chrome.runtime && typeof chrome.runtime.getManifest === "function" && chrome.runtime.getManifest().version) || "2.2.0";
  const st = shihabRuntimeState.shihabUpdateState || {};
  let bestVer = shihabNormalizeVersion(st.latestVersion || "");
  let bestUrl = (st.latestHtmlUrl && SHIHAB_PINNED_RELEASE_URL_RX.test(st.latestHtmlUrl))
    ? st.latestHtmlUrl
    : SHIHAB_UPDATE_RELEASES_WEB_URL;

  if (desktopPing && desktopPing.updateAvailable && desktopPing.latestVersion) {
    const bridgeVer = shihabNormalizeVersion(desktopPing.latestVersion);
    if (bestVer === "0.0.0" || shihabCompareVersions(bridgeVer, bestVer) > 0) {
      bestVer = bridgeVer;
      if (desktopPing.latestHtmlUrl && SHIHAB_PINNED_RELEASE_URL_RX.test(desktopPing.latestHtmlUrl)) {
        bestUrl = desktopPing.latestHtmlUrl;
      }
    }
  }

  const desktopCurVer = (desktopPing && desktopPing.version) ? shihabNormalizeVersion(desktopPing.version) : "";
  const validLatest = bestVer && bestVer !== "0.0.0";
  const newerThanExt = validLatest && shihabCompareVersions(bestVer, manifestVer) > 0;
  const newerThanDesktop = validLatest && desktopCurVer && desktopCurVer !== "0.0.0" && shihabCompareVersions(bestVer, desktopCurVer) > 0;
  const updateAvail = Boolean(newerThanExt || newerThanDesktop || (desktopPing && desktopPing.updateAvailable));
  const dismissed = Boolean(validLatest && st.dismissedVersion && shihabCompareVersions(st.dismissedVersion, bestVer) >= 0);

  return {
    updateAvailable: updateAvail,
    latestVersion: validLatest ? bestVer : "",
    latestHtmlUrl: bestUrl,
    dismissed: dismissed
  };
}

let shihabUpdateHydratePromise = null;
function shihabEnsureUpdateStateHydrated() {
  if (shihabRuntimeState.shihabUpdateStateHydrated) {
    return Promise.resolve();
  }
  if (!shihabUpdateHydratePromise) {
    shihabUpdateHydratePromise = (async () => {
      try {
        const stored = await chrome.storage.local.get([SHIHAB_UPDATE_STORAGE_KEY]).catch(() => ({}));
        if (stored && stored[SHIHAB_UPDATE_STORAGE_KEY] && typeof stored[SHIHAB_UPDATE_STORAGE_KEY] === "object") {
          shihabRuntimeState.shihabUpdateState = Object.assign(
            {},
            shihabRuntimeState.shihabUpdateState,
            stored[SHIHAB_UPDATE_STORAGE_KEY]
          );
        }
      } catch (_) {
      } finally {
        shihabRuntimeState.shihabUpdateStateHydrated = true;
      }
    })();
  }
  return shihabUpdateHydratePromise;
}

async function shihabNotifyActiveTabAboutUpdate(notice) {
  if (!notice || !notice.updateAvailable || !notice.latestVersion || notice.dismissed) {
    return;
  }
  if (shihabRuntimeState.shihabLastNotifiedTabUpdateVer === notice.latestVersion) {
    return;
  }
  shihabRuntimeState.shihabLastNotifiedTabUpdateVer = notice.latestVersion;
  try {
    const tabs = await chrome.tabs.query({ active: true, currentWindow: true });
    const tab = tabs && tabs[0];
    if (tab && typeof tab.id === "number" && /^https?:\/\//i.test(tab.url || "")) {
      await chrome.tabs.sendMessage(
        tab.id,
        {
          shihabCmd: "shihab_update_available",
          notice: notice,
          mehediDesktopOnline: shihabRuntimeState.mehediDesktopOnline
        },
        { frameId: 0 }
      );
    }
  } catch (_) {}
}

let shihabWebUpdateCheckInFlight = null;

async function shihabCheckLatestReleaseFromGitHubWeb(forceCheck) {
  if (shihabWebUpdateCheckInFlight) return shihabWebUpdateCheckInFlight;
  shihabWebUpdateCheckInFlight = (async () => {
    try {
      await shihabEnsureUpdateStateHydrated();

      const now = Date.now();
      const prevChecked = Number(shihabRuntimeState.shihabUpdateState.checkedAtMs || 0);
      if (!forceCheck && prevChecked > 0 && (now - prevChecked) < SHIHAB_UPDATE_CHECK_INTERVAL_MS && shihabRuntimeState.shihabUpdateState.latestVersion) {
        return shihabComputeEffectiveUpdateNotice(null);
      }

      const shihabFetchWithTimeout = async (mehediMethod) => {
        const ctl = typeof AbortController === "function" ? new AbortController() : null;
        const timer = ctl ? setTimeout(() => { try { ctl.abort(); } catch (_) {} }, 12000) : null;
        try {
          return await fetch(SHIHAB_UPDATE_LATEST_WEB_URL, {
            method: mehediMethod,
            redirect: "follow",
            cache: "no-store",
            signal: ctl ? ctl.signal : undefined
          });
        } finally {
          if (timer) clearTimeout(timer);
        }
      };

      // Use lightweight HEAD redirect check first to resolve /releases/tag/vX.Y.Z without downloading full HTML;
      // fall back to GET only if HEAD fails or doesn't redirect to a tag URL.
      let resp = await shihabFetchWithTimeout("HEAD").catch(() => null);
      let resolvedUrl = (resp && resp.ok) ? String(resp.url || "") : "";
      let tagMatch = resolvedUrl.match(/\/releases\/tag\/([^/?#]+)/i);
      let tagName = tagMatch ? decodeURIComponent(tagMatch[1]) : "";

      if (!tagName) {
        resp = await shihabFetchWithTimeout("GET").catch(() => null);
        if (!resp || !resp.ok) {
          return shihabComputeEffectiveUpdateNotice(null);
        }
        resolvedUrl = String(resp.url || "");
        tagMatch = resolvedUrl.match(/\/releases\/tag\/([^/?#]+)/i);
        tagName = tagMatch ? decodeURIComponent(tagMatch[1]) : "";
        if (!tagName) {
          const htmlSlice = (await resp.text().catch(() => "")).slice(0, 262144);
          const bodyMatch = htmlSlice.match(/\/sshihabb007\/MHS-DOWNLOAD-MANAGER(?:-RUST-)?\/releases\/tag\/(v?[0-9]+(?:\.[0-9]+)+(?:-[A-Za-z0-9.-]+)?)/i);
          if (bodyMatch) {
            tagName = decodeURIComponent(bodyMatch[1]);
            resolvedUrl = `https://github.com/sshihabb007/MHS-DOWNLOAD-MANAGER-RUST-/releases/tag/${encodeURIComponent(tagName)}`;
          }
        }
      }

      const cleanVer = shihabNormalizeVersion(tagName);
      if (cleanVer && cleanVer !== "0.0.0") {
        shihabRuntimeState.shihabUpdateState.latestVersion = cleanVer;
        shihabRuntimeState.shihabUpdateState.latestHtmlUrl = SHIHAB_PINNED_RELEASE_URL_RX.test(resolvedUrl)
          ? resolvedUrl
          : SHIHAB_UPDATE_RELEASES_WEB_URL;
        shihabRuntimeState.shihabUpdateState.checkedAtMs = Date.now();
        shihabPersistStoredUpdateState();
        mehediUpdateToolbarBadgeForTab(null);
        const effective = shihabComputeEffectiveUpdateNotice(null);
        if (effective.updateAvailable && !effective.dismissed) {
          await shihabNotifyActiveTabAboutUpdate(effective);
        }
        return effective;
      }
      shihabRuntimeState.shihabUpdateState.checkedAtMs = Date.now();
      shihabPersistStoredUpdateState();
      return shihabComputeEffectiveUpdateNotice(null);
    } catch (_) {
      return shihabComputeEffectiveUpdateNotice(null);
    } finally {
      shihabWebUpdateCheckInFlight = null;
    }
  })();
  return shihabWebUpdateCheckInFlight;
}

function mehediUpdateToolbarBadgeForTab(shihabSpecificTabId) {
  const effectiveUpd = shihabComputeEffectiveUpdateNotice(null);
  let shihabNextText = "";
  let mehediNextColor = "";
  if (!shihabRuntimeState.mehediDesktopOnline) {
    shihabNextText = "OFF";
    mehediNextColor = "#ef4444";
  } else if (!shihabRuntimeState.shihabIntegrationEnabled) {
    shihabNextText = "PAUS";
    mehediNextColor = "#f59e0b";
  } else if (effectiveUpd.updateAvailable && !effectiveUpd.dismissed) {
    shihabNextText = "NEW";
    mehediNextColor = "#7c3aed";
  }
  const shihabGlobalBadgeKey = `${shihabNextText}|${mehediNextColor}`;
  if (shihabRuntimeState.shihabLastGlobalBadgeKey !== shihabGlobalBadgeKey) {
    shihabRuntimeState.shihabLastGlobalBadgeKey = shihabGlobalBadgeKey;
    try {
      chrome.action.setBadgeText({ text: shihabNextText });
      if (mehediNextColor) {
        chrome.action.setBadgeBackgroundColor({ color: mehediNextColor });
      }
    } catch (_) {}
  }
  if (typeof shihabSpecificTabId === "number" && shihabSpecificTabId >= 0) {
    const mehediStreams = shihabRuntimeState.mehediDetectedStreamsByTab.get(shihabSpecificTabId) || [];
    if (mehediStreams.length > 0) {
      try {
        chrome.action.setBadgeText({ tabId: shihabSpecificTabId, text: String(Math.min(99, mehediStreams.length)) });
        chrome.action.setBadgeBackgroundColor({ tabId: shihabSpecificTabId, color: "#2563eb" });
      } catch (_) {}
    }
  }
}

async function shihabResolveYouTubeStreamsViaDesktopForTab(
  mehediTabId,
  shihabVideoId,
  mehediTitleHint,
  shihabVisitorData,
  mehediForce
) {
  if (typeof mehediTabId !== "number" || mehediTabId < 0 || !shihabVideoId || !/^[A-Za-z0-9_-]{11}$/.test(shihabVideoId)) {
    return { ok: false, shihabUsePageFallback: false };
  }

  const shihabInFlightKey = `${mehediTabId}:${shihabVideoId}`;
  if (!mehediForce && shihabRuntimeState.shihabInFlightYtResolves.has(shihabInFlightKey)) {
    return shihabRuntimeState.shihabInFlightYtResolves.get(shihabInFlightKey);
  }

  const mehediWorkPromise = (async () => {
    try {
      // Purge any stale poisoned c=WEB googlevideo entries on this tab
      const shihabCurList = shihabRuntimeState.mehediDetectedStreamsByTab.get(mehediTabId);
      if (Array.isArray(shihabCurList) && shihabCurList.length > 0) {
        const mehediCleaned = shihabCurList.filter((shihabRec) => !shihabIsPoisonedYouTubeWebUrl(shihabRec.shihabStreamUrl));
        if (mehediCleaned.length !== shihabCurList.length) {
          shihabRuntimeState.mehediDetectedStreamsByTab.set(mehediTabId, mehediCleaned);
        }
      }

      const shihabYtQuery =
        `/shihab/yt-streams?videoId=${encodeURIComponent(shihabVideoId)}` +
        (shihabVisitorData ? `&visitorData=${encodeURIComponent(shihabVisitorData)}` : "") +
        (mehediForce ? "&force=1" : "");

      let mehediBridgeRes = await mehediCallDesktopBridge(shihabYtQuery, "GET", null, 9000);
      if (!mehediBridgeRes) {
        // Bounded fallback to Native Messaging stdio only on transport/auth failure (not structured { ok: false } JSON)
        try {
          mehediBridgeRes = await shihabSendNativeMessageWithTimeout({
            action: "yt-streams",
            videoId: shihabVideoId,
            visitorData: shihabVisitorData || "",
            force: Boolean(mehediForce)
          }, 9500);
        } catch (_) {}
      }

      if (!mehediBridgeRes || !mehediBridgeRes.ok || !Array.isArray(mehediBridgeRes.streams) || mehediBridgeRes.streams.length === 0) {
        return { ok: false, shihabUsePageFallback: true };
      }

      shihabRuntimeState.mehediDesktopOnline = true;
      const shihabFinalTitle = String(mehediBridgeRes.title || mehediTitleHint || "");
      const mehediDurationSec = Number(mehediBridgeRes.durationSec || 0);
      const shihabYtGrp = `yt:${shihabVideoId}`;
      const mehediWatchRef = `https://www.youtube.com/watch?v=${shihabVideoId}`;

      for (const shihabSt of mehediBridgeRes.streams) {
        if (!shihabSt || !shihabSt.url) continue;
        shihabUpsertTabStreamRecord(mehediTabId, {
          shihabStreamUrl: shihabSt.url,
          mehediMimeType: shihabSt.mimeType || "",
          shihabCodecs: shihabSt.codecs || "",
          shihabExt: shihabSt.ext || (shihabSt.trackRole === "audio" ? "m4a" : "mp4"),
          shihabSizeBytes: Number(shihabSt.sizeBytes || -1),
          shihabExactSizeKnown: Number(shihabSt.sizeBytes || -1) > 0,
          mehediTrackRole: shihabSt.trackRole || (shihabSt.hasVideo ? "video_only" : "audio"),
          shihabWidth: Number(shihabSt.width || 0),
          mehediHeight: Number(shihabSt.height || 0),
          mehediDurationSec: mehediDurationSec,
          shihabResolution: shihabSt.resolution || "",
          mehediBandwidth: Number(shihabSt.bitrate || 0),
          shihabGroupKey: shihabYtGrp,
          shihabFromManifest: true,
          mehediShortcode: shihabVideoId,
          mehediAltIds: [shihabVideoId, shihabYtGrp],
          shihabTitleHint: shihabFinalTitle,
          mehediAudioCompanionUrl: shihabSt.audioCompanionUrl || "",
          shihabAudioCompanionBytes: Number(shihabSt.audioCompanionBytes || -1),
          mehediCustomUserAgent: shihabSt.userAgent || "",
          shihabIsOriginalAudio: Boolean(shihabSt.isOriginalAudio),
          mehediIsHdr: Boolean(shihabSt.isHdr),
          shihabOrigin: "",
          mehediCapturedReferer: mehediWatchRef,
          mehediOmitCookies: true,
          shihabSkipBinaryProbe: true
        });
      }

      shihabPushUpdatedStreamsToTab(mehediTabId);
      return { ok: true, shihabUsePageFallback: false };
    } catch (_) {
      return { ok: false, shihabUsePageFallback: true };
    } finally {
      shihabRuntimeState.shihabInFlightYtResolves.delete(shihabInFlightKey);
    }
  })();

  shihabRuntimeState.shihabInFlightYtResolves.set(shihabInFlightKey, mehediWorkPromise);
  return mehediWorkPromise;
}

async function mehediEnsureYouTubeTabResolvedIfApplicable(shihabTabId, mehediForce) {
  if (typeof shihabTabId !== "number" || shihabTabId < 0) return;
  try {
    const shihabTabObj = await chrome.tabs.get(shihabTabId);
    const mehediVidId = shihabTabObj ? mehediExtractYouTubeVideoIdFromPageUrl(shihabTabObj.url || "") : "";
    if (!mehediVidId) return;
    const shihabYtGrp = `yt:${mehediVidId}`;
    const mehediExisting = shihabRuntimeState.mehediDetectedStreamsByTab.get(shihabTabId) || [];
    const shihabAlreadyHasGroup = mehediExisting.some(
      (mehediR) => mehediR && mehediR.shihabGroupKey === shihabYtGrp && Boolean(mehediR.mehediCustomUserAgent)
    );
    if (mehediForce || !shihabAlreadyHasGroup) {
      await shihabResolveYouTubeStreamsViaDesktopForTab(shihabTabId, mehediVidId, "", "", Boolean(mehediForce));
    }
  } catch (_) {}
}

const SHIHAB_EXTENSION_PAGE_ONLY_CMDS = new Set([
  "shihab_pair_remote_server",
  "shihab_unpair_remote_server",
  "shihab_set_active_server",
  "shihab_get_servers_state",
  "shihab_toggle_integration",
  "shihab_show_desktop_app",
  "shihab_query_video_info",
  "mehedi_grab_tab_links"
]);

chrome.runtime.onMessage.addListener((shihabMsg, mehediSender, shihabSendResponse) => {
  if (mehediSender && mehediSender.id && mehediSender.id !== chrome.runtime.id) {
    return false;
  }
  if (!shihabMsg || typeof shihabMsg !== "object") {
    return false;
  }

  const isExtensionPage = Boolean(
    mehediSender &&
    !mehediSender.tab &&
    typeof mehediSender.url === "string" &&
    mehediSender.url.startsWith(chrome.runtime.getURL(""))
  );
  const shihabHasTabSender = Boolean(mehediSender && mehediSender.tab);
  const mehediTabId = shihabHasTabSender && typeof mehediSender.tab.id === "number" ? mehediSender.tab.id : -1;
  const shihabSenderFrameId = mehediSender && typeof mehediSender.frameId === "number" ? mehediSender.frameId : 0;
  const shihabSenderTabIncognito = shihabHasTabSender ? Boolean(mehediSender.tab.incognito) : false;
  if (shihabHasTabSender && mehediTabId >= 0 && shihabSenderTabIncognito) {
    shihabRuntimeState.shihabIncognitoTabIds.add(mehediTabId);
  }

  if (
    shihabHasTabSender &&
    mehediTabId >= 0 &&
    typeof mehediSender.tab.url === "string" &&
    /^https?:\/\//i.test(mehediSender.tab.url) &&
    !shihabRuntimeState.shihabLastMainUrlByTab.has(mehediTabId)
  ) {
    shihabRuntimeState.shihabLastMainUrlByTab.set(mehediTabId, mehediSender.tab.url.split("#")[0]);
  }

  // Strict sender privilege separation: admin/popup commands are allowed ONLY from extension pages!
  if (SHIHAB_EXTENSION_PAGE_ONLY_CMDS.has(shihabMsg.shihabCmd) && !isExtensionPage) {
    shihabSendResponse({ ok: false, error: "Forbidden" });
    return false;
  }

  if (shihabMsg.shihabCmd === "mehedi_resolve_youtube_video") {
    const shihabTargetTabId = shihabHasTabSender
      ? mehediTabId
      : (typeof shihabMsg.mehediTabId === "number" && shihabMsg.mehediTabId >= 0 ? shihabMsg.mehediTabId : -1);
    const mehediVidId = String(shihabMsg.shihabVideoId || "");

    // Strictly gate YouTube resolution (which invokes Desktop Bridge / Native Host) to authentic YouTube pages!
    if (shihabHasTabSender) {
      const shihabSenderTabUrl = (mehediSender.tab && typeof mehediSender.tab.url === "string") ? mehediSender.tab.url : "";
      if (!shihabIsYouTubePageUrl(shihabSenderTabUrl)) {
        shihabSendResponse({ ok: false, shihabUsePageFallback: false, mehediStreams: [] });
        return false;
      }
      if (mehediTabId >= 0) {
        shihabTrackActiveMediaFrame(mehediTabId, shihabSenderFrameId);
      }
    } else if (!isExtensionPage) {
      shihabSendResponse({ ok: false, shihabUsePageFallback: false, mehediStreams: [] });
      return false;
    }

    (async () => {
      if (isExtensionPage && shihabTargetTabId >= 0) {
        const shihabTargetUrl = await shihabResolveAuthoritativeTabUrl(shihabTargetTabId);
        if (!shihabIsYouTubePageUrl(shihabTargetUrl)) {
          shihabSendResponse({ ok: false, shihabUsePageFallback: false, mehediStreams: [] });
          return;
        }
      } else if (isExtensionPage) {
        if (!shihabIsYouTubePageUrl(String(shihabMsg.shihabPageUrl || ""))) {
          shihabSendResponse({ ok: false, shihabUsePageFallback: false, mehediStreams: [] });
          return;
        }
      }
      const shihabResObj = await shihabResolveYouTubeStreamsViaDesktopForTab(
        shihabTargetTabId,
        mehediVidId,
        String(shihabMsg.mehediTitleHint || ""),
        String(shihabMsg.shihabVisitorData || ""),
        Boolean(shihabMsg.mehediForce)
      );
      const mehediEnriched = shihabResObj && shihabResObj.ok
        ? await mehediEnrichStreamDisplayNamesForTab(shihabTargetTabId, { skipDomCaptionQuery: shihabHasTabSender })
        : [];
      shihabSendResponse({
        ok: Boolean(shihabResObj && shihabResObj.ok),
        shihabUsePageFallback: Boolean(shihabResObj && shihabResObj.shihabUsePageFallback),
        mehediStreams: mehediEnriched || []
      });
    })().catch(() => {
      shihabSendResponse({ ok: false, shihabUsePageFallback: true, mehediStreams: [] });
    });
    return true;
  }

  if (shihabMsg.shihabCmd === "mehedi_register_manifest_streams" && mehediTabId >= 0) {
    const shihabRawList = Array.isArray(shihabMsg.shihabStreams) ? shihabMsg.shihabStreams : [];
    const shihabList = shihabRawList.length > 120 ? shihabRawList.slice(0, 120) : shihabRawList;
    const mehediIsReplayBatch = Boolean(shihabMsg.shihabIsReplay);
    const shihabAuthSenderRef =
      (typeof mehediSender.url === "string" && /^https?:\/\//i.test(mehediSender.url) ? mehediSender.url : "") ||
      (mehediSender.tab && typeof mehediSender.tab.url === "string" && /^https?:\/\//i.test(mehediSender.tab.url) ? mehediSender.tab.url : "");
    const shihabSenderTabUrl =
      (mehediSender.tab && typeof mehediSender.tab.url === "string" && /^https?:\/\//i.test(mehediSender.tab.url) ? mehediSender.tab.url : "") ||
      shihabRuntimeState.shihabLastMainUrlByTab.get(mehediTabId) ||
      "";
    const shihabAllowRoutablePrivateLan = shihabIsRoutablePrivateLanUrl(shihabSenderTabUrl);
    let shihabAuthSenderOrigin = "";
    try {
      if (shihabAuthSenderRef) shihabAuthSenderOrigin = new URL(shihabAuthSenderRef).origin;
    } catch (_) {}
    shihabTrackActiveMediaFrame(mehediTabId, shihabSenderFrameId);
    for (const mehediItem of shihabList) {
      if (!mehediItem || typeof mehediItem.shihabUrl !== "string") continue;
      const shihabNormManifestUrl = shihabNormalizeMediaStreamUrl(mehediItem.shihabUrl).shihabCleanUrl;
      if (!shihabNormManifestUrl || !/^https?:\/\//i.test(shihabNormManifestUrl) || shihabIsDisallowedPrivateOrLocalUrl(shihabNormManifestUrl, shihabAllowRoutablePrivateLan)) continue;
      shihabUpsertTabStreamRecord(mehediTabId, {
        shihabStreamUrl: shihabNormManifestUrl,
        mehediMimeType: mehediItem.mehediMimeType || "",
        shihabExt: mehediItem.shihabExt || "",
        shihabCodecs: mehediItem.shihabCodecs || "",
        shihabSizeBytes: Number(mehediItem.shihabSizeBytes || -1),
        mehediTrackRole: mehediItem.mehediTrackRole || "",
        shihabWidth: Number(mehediItem.shihabWidth || 0),
        mehediHeight: Number(mehediItem.mehediHeight || 0),
        mehediDurationSec: Number(mehediItem.mehediDurationSec || 0),
        shihabResolution: mehediItem.shihabResolution || "",
        mehediBandwidth: Number(mehediItem.mehediBandwidth || 0),
        shihabGroupKey: mehediItem.shihabGroupKey || "",
        shihabFromManifest: true,
        shihabIsReplay: mehediIsReplayBatch,
        mehediShortcode: mehediItem.mehediShortcode || "",
        mehediAltIds: Array.isArray(mehediItem.mehediAltIds) ? mehediItem.mehediAltIds : [],
        shihabTitleHint: mehediItem.shihabTitleHint || "",
        mehediAudioCompanionUrl: mehediItem.mehediAudioCompanionUrl || "",
        shihabAudioCompanionBytes: Number(mehediItem.shihabAudioCompanionBytes || -1),
        mehediParentMasterUrl: mehediItem.mehediParentMasterUrl || "",
        shihabFrameId: shihabSenderFrameId,
        mehediCapturedReferer: shihabAuthSenderRef,
        shihabOrigin: shihabAuthSenderOrigin,
        mehediCustomUserAgent: mehediItem.mehediCustomUserAgent || "",
        shihabIsOriginalAudio: Boolean(mehediItem.shihabIsOriginalAudio),
        mehediIsHdr: Boolean(mehediItem.mehediIsHdr),
        shihabSkipBinaryProbe: Boolean(mehediItem.shihabSkipBinaryProbe || mehediItem.mehediCustomUserAgent)
      });
    }
    shihabPushUpdatedStreamsToTab(mehediTabId);
    shihabSendResponse({ ok: true });
    return false;
  }

  if (shihabMsg.shihabCmd === "shihab_retrack_active_video") {
    const shihabTargetTabId = shihabHasTabSender
      ? mehediTabId
      : (typeof shihabMsg.mehediTabId === "number" && shihabMsg.mehediTabId >= 0 ? shihabMsg.mehediTabId : -1);
    if (shihabHasTabSender && mehediTabId >= 0) {
      shihabTrackActiveMediaFrame(mehediTabId, shihabSenderFrameId);
    }
    if (shihabTargetTabId >= 0) {
      (async () => {
        await shihabSessionHydratePromise;
        const mehediKeepUrls = new Set(Array.isArray(shihabMsg.shihabKeepUrls) ? shihabMsg.shihabKeepUrls : []);
        const shihabKeepGroup = String(shihabMsg.mehediKeepGroupKey || "");
        const shihabPreserveFeedSiblings = Boolean(shihabMsg.shihabPreserveSiblingFeedStreams);
        const mehediExistingList = shihabRuntimeState.mehediDetectedStreamsByTab.get(shihabTargetTabId) || [];
        // On single-video pages, narrow stale SPA streams using keepUrls / keepGroup / altIds;
        // on multi-video social feeds (e.g. Facebook Home Feed), NEVER cannibalize sibling feed videos!
        if (!shihabPreserveFeedSiblings && (mehediKeepUrls.size > 0 || shihabKeepGroup)) {
          const shihabFiltered = mehediExistingList.filter((mehediRec) =>
            mehediKeepUrls.has(mehediRec.shihabStreamUrl) ||
            (shihabKeepGroup && (
              mehediRec.shihabGroupKey === shihabKeepGroup ||
              (Array.isArray(mehediRec.mehediAltIds) && mehediRec.mehediAltIds.includes(shihabKeepGroup))
            ))
          );
          if (shihabFiltered.length > 0) {
            shihabRuntimeState.mehediDetectedStreamsByTab.set(shihabTargetTabId, shihabFiltered);
            shihabSchedulePersistTabStreams();
          }
        }
        // Retry unexpanded HLS masters AND transiently failed binary header probes ONLY for this tab's streams!
        const shihabCurrentList = shihabRuntimeState.mehediDetectedStreamsByTab.get(shihabTargetTabId) || [];
        const shihabTabExp = shihabGetExpandedHlsSetForTab(shihabTargetTabId);
        for (const shihabRec of shihabCurrentList) {
          if (!shihabRec || !shihabRec.shihabStreamUrl) continue;
          const shihabProbeEntry = shihabRuntimeState.mehediContainerProbeCache.get(shihabRec.shihabStreamUrl);
          if (shihabProbeEntry && shihabProbeEntry.shihabProbeStatus === "failed") {
            shihabRuntimeState.mehediContainerProbeCache.delete(shihabRec.shihabStreamUrl);
          }
          if (shihabRec.shihabExt === "m3u8" && !shihabRec.shihabResolution && !shihabRec.mehediParentMasterUrl && !shihabTabExp.has(shihabRec.shihabStreamUrl)) {
            shihabExpandHlsMasterPlaylistOnce(shihabRec.shihabStreamUrl, shihabTargetTabId, shihabRec);
          } else if (!shihabRec.shihabSkipBinaryProbe && shihabRec.shihabExt !== "m3u8" && (!shihabRec.shihabResolution || !shihabRec.mehediTrackRole)) {
            shihabEnqueueBinaryHeaderProbe(shihabRec, shihabTargetTabId);
          }
        }
        if (!shihabMsg.shihabAlreadyPingedPage) {
          chrome.tabs.sendMessage(shihabTargetTabId, { shihabCmd: "mehedi_trigger_page_retrack" }).catch(() => {});
        }
        await mehediEnsureYouTubeTabResolvedIfApplicable(shihabTargetTabId, true);
        const shihabRefreshed = await mehediEnrichStreamDisplayNamesForTab(shihabTargetTabId, { skipDomCaptionQuery: shihabHasTabSender });
        shihabPushUpdatedStreamsToTab(shihabTargetTabId, true);
        shihabSendResponse({ ok: true, mehediStreams: shihabRefreshed || [] });
      })().catch(() => shihabSendResponse({ ok: true, mehediStreams: [] }));
      return true;
    }
    shihabSendResponse({ ok: false, mehediStreams: [] });
    return false;
  }

  if (
    (shihabMsg.shihabCmd === "mehedi_user_download_gesture" || shihabMsg.shihabCmd === "mehedi_key_modifier_state") &&
    mehediTabId >= 0
  ) {
    if (shihabMsg.shihabAltPressed) {
      shihabRuntimeState.mehediAltBypassUntilMsByTab.set(mehediTabId, Date.now() + 2500);
    }
    if (shihabMsg.mehediInsertPressed) {
      shihabRuntimeState.shihabForceCaptureUntilMsByTab.set(mehediTabId, Date.now() + 2500);
    }
    if (shihabMsg.shihabCmd === "mehedi_user_download_gesture" && shihabMsg.shihabIsGesture !== false) {
      mehediRecordTrustedUserGesture(
        mehediTabId,
        String(shihabMsg.shihabPageUrl || (mehediSender && mehediSender.tab ? mehediSender.tab.url : "") || ""),
        String(shihabMsg.mehediClickedHref || "")
      );
    }
    shihabSendResponse({ ok: true });
    return false;
  }

  if (shihabMsg.shihabCmd === "shihab_query_tab_streams") {
    const shihabTargetTabId = shihabHasTabSender
      ? mehediTabId
      : (typeof shihabMsg.mehediTabId === "number" ? shihabMsg.mehediTabId : -1);
    const shihabForceSync = Boolean(shihabMsg.shihabForceBridgeSync);
    if (shihabHasTabSender && mehediTabId >= 0) {
      shihabTrackActiveMediaFrame(mehediTabId, shihabSenderFrameId);
    }
    if (isExtensionPage && shihabForceSync) {
      shihabKickRelayPollerSoon(90000);
    }
    (async () => {
      await shihabSessionHydratePromise;
      await shihabEnsureUpdateStateHydrated();
      let mehediPing = null;
      if (shihabForceSync) {
        mehediPing = await shihabSyncDesktopConfiguration(false);
      } else {
        // Non-blocking fast path so offline mdm.exe NEVER stalls or times out stream delivery!
        if (shihabRuntimeState.mehediDesktopOnline) {
          mehediPing = {
            ok: true,
            integrationEnabled: shihabRuntimeState.shihabIntegrationEnabled,
            version: shihabRuntimeState.shihabLastBridgeVersion || "",
            panelMiniMode: Boolean(shihabRuntimeState.shihabPanelMiniMode),
            preventKey: shihabRuntimeState.shihabPreventKey || "Alt",
            forceKey: shihabRuntimeState.mehediForceKey || "Ins"
          };
        }
        if ((Date.now() - shihabRuntimeState.shihabLastConfigSyncMs) > 6000) {
          shihabSyncDesktopConfiguration(false).catch(() => {});
        }
      }
      shihabCheckLatestReleaseFromGitHubWeb(false).catch(() => {});
      await mehediEnsureYouTubeTabResolvedIfApplicable(shihabTargetTabId, false);
      const shihabEnrichedStreams = await mehediEnrichStreamDisplayNamesForTab(shihabTargetTabId, {
        skipDomCaptionQuery: shihabHasTabSender
      });
      const shihabNotice = shihabComputeEffectiveUpdateNotice(mehediPing);
      shihabSendResponse({
        mehediOnline: shihabRuntimeState.mehediDesktopOnline,
        shihabEnabled: shihabRuntimeState.shihabIntegrationEnabled,
        shihabAuthFailed: Boolean(shihabRuntimeState.shihabBridgeAuthFailed),
        mehediShowVideoPanel: shihabRuntimeState.mehediShowVideoPanel !== false,
        shihabBridgeInfo: mehediPing,
        shihabUpdateNotice: shihabNotice,
        shihabSenderFrameId: shihabSenderFrameId,
        mehediStreams: shihabEnrichedStreams || []
      });
    })().catch(() => {
      shihabSendResponse({
        mehediOnline: shihabRuntimeState.mehediDesktopOnline,
        shihabEnabled: shihabRuntimeState.shihabIntegrationEnabled,
        shihabAuthFailed: Boolean(shihabRuntimeState.shihabBridgeAuthFailed),
        mehediShowVideoPanel: true,
        shihabBridgeInfo: null,
        shihabUpdateNotice: shihabComputeEffectiveUpdateNotice(null),
        shihabSenderFrameId: shihabSenderFrameId,
        mehediStreams: []
      });
    });
    return true;
  }

  if (shihabMsg.shihabCmd === "mehedi_send_download_now") {
    const shihabResolvedTabId = shihabHasTabSender
      ? mehediTabId
      : (typeof shihabMsg.shihabTabId === "number" && shihabMsg.shihabTabId >= 0 ? shihabMsg.shihabTabId : -1);
    const shihabResolvedIncog = shihabHasTabSender
      ? shihabSenderTabIncognito
      : (Boolean(shihabMsg.shihabIncognito) || shihabIsTabIncognito(shihabResolvedTabId, undefined));

    // Cookie guard for content-script download triggers: only attach browser cookies if target URL shares
    // sender tab or iframe's registrable site/origin, OR was observed/expanded via webRequest in sender tab, OR is a known video CDN!
    let mehediEffectiveOmitCookies = shihabMsg.mehediOmitCookies;
    if (shihabHasTabSender && typeof shihabMsg.shihabUrl === "string" && /^https?:\/\//i.test(shihabMsg.shihabUrl)) {
      let shihabCookieAllowed = false;
      const shihabTabUrl = (mehediSender.tab && mehediSender.tab.url) || shihabRuntimeState.shihabLastMainUrlByTab.get(mehediTabId) || "";
      const shihabFrameUrl = (typeof mehediSender.url === "string" && mehediSender.url) || "";
      if (
        (shihabTabUrl && shihabUrlsShareRegistrableSite(shihabMsg.shihabUrl, shihabTabUrl)) ||
        (shihabFrameUrl && shihabUrlsShareRegistrableSite(shihabMsg.shihabUrl, shihabFrameUrl))
      ) {
        shihabCookieAllowed = true;
      } else {
        const shihabNormTarget = shihabNormalizeMediaStreamUrl(shihabMsg.shihabUrl).shihabCleanUrl;
        if (shihabIsUrlObservedInTab(mehediTabId, shihabMsg.shihabUrl, shihabNormTarget)) {
          shihabCookieAllowed = true;
        } else {
          try {
            const shihabTargetHost = new URL(shihabMsg.shihabUrl).hostname;
            if (shihabIsKnownVideoCdnHost(shihabTargetHost)) {
              shihabCookieAllowed = true;
            }
          } catch (_) {}
        }
      }
      if (!shihabCookieAllowed) {
        mehediEffectiveOmitCookies = true;
      }
    }

    shihabDispatchSingleUrlToDesktopDetailed({
      shihabUrl: shihabMsg.shihabUrl,
      mehediReferrer: shihabMsg.mehediReferrer || (shihabHasTabSender ? (mehediSender.tab.url || "") : ""),
      shihabFileName: shihabMsg.shihabFileName || "",
      mehediMimeType: shihabMsg.mehediMimeType || "",
      shihabFileSize: shihabMsg.shihabFileSize || -1,
      mehediTabTitle: shihabMsg.mehediTabTitle || (shihabHasTabSender ? (mehediSender.tab.title || "") : ""),
      shihabOrigin: shihabMsg.shihabOrigin || "",
      mehediOmitCookies: mehediEffectiveOmitCookies,
      mehediUserAgent: shihabMsg.mehediUserAgent || "",
      mehediAudioCompanionUrl: shihabMsg.mehediAudioCompanionUrl || "",
      shihabAudioCompanionBytes: shihabMsg.shihabAudioCompanionBytes || -1,
      shihabQualityLabel: shihabMsg.shihabQualityLabel || "",
      shihabTabId: shihabResolvedTabId,
      shihabIncognito: shihabResolvedIncog
    }).then((shihabRes) => {
      const shihabSentOk = Boolean(shihabRes && shihabRes.ok);
      const shihabErrMsg = shihabSentOk
        ? ""
        : ((shihabRes && shihabRes.message) || "Launch mdm.exe (MHS Download Manager) first to receive downloads.");
      shihabSendResponse({
        ok: shihabSentOk,
        message: shihabErrMsg,
        mehediError: shihabErrMsg
      });
    }).catch(() => {
      const shihabFallbackMsg = "Launch mdm.exe (MHS Download Manager) first to receive downloads.";
      shihabSendResponse({
        ok: false,
        message: shihabFallbackMsg,
        mehediError: shihabFallbackMsg
      });
    });
    return true;
  }

  if (shihabMsg.shihabCmd === "shihab_relay_chunk_from_tab") {
    // Strictly verify sender tab owns this active relay job before forwarding chunks to local bridge!
    const shihabJobId = String(shihabMsg.shihabJobId || "").trim();
    if (!shihabHasTabSender || mehediTabId < 0 || !shihabJobId || shihabRuntimeState.activeRelayJobOwnerTabById.get(shihabJobId) !== mehediTabId) {
      shihabSendResponse({ ok: false, cancelled: false });
      return false;
    }
    (async () => {
      try {
        const mehediB64 = typeof shihabMsg.mehediBase64Chunk === "string" ? shihabMsg.mehediBase64Chunk : "";
        const mehediOff = Number(shihabMsg.mehediOffset);
        const shihabTot = Number(shihabMsg.shihabTotal);
        if (mehediB64.length > 8388608 || !Number.isFinite(mehediOff) || mehediOff < 0) {
          shihabSendResponse({ ok: false, cancelled: false });
          return;
        }
        const mehediBinStr = atob(mehediB64);
        const shihabBytes = new Uint8Array(mehediBinStr.length);
        for (let mehediI = 0; mehediI < mehediBinStr.length; mehediI++) {
          shihabBytes[mehediI] = mehediBinStr.charCodeAt(mehediI);
        }
        const shihabSafeTot = Number.isFinite(shihabTot) ? Math.trunc(shihabTot) : -1;
        const mehediResp = await mehediAuthenticatedBridgeFetch(
          `/shihab/relay-chunk?jobId=${encodeURIComponent(shihabJobId)}&offset=${Math.trunc(mehediOff)}&total=${shihabSafeTot}`,
          {
            method: "POST",
            headers: { "Content-Type": "application/octet-stream" },
            body: shihabBytes.buffer
          }
        );
        shihabSendResponse({ ok: mehediResp.ok, cancelled: mehediResp.status === 410 });
      } catch (shihabErr) {
        shihabSendResponse({ ok: false, cancelled: false });
      }
    })();
    return true;
  }

  if (shihabMsg.shihabCmd === "shihab_relay_done_from_tab") {
    const shihabDoneJobId = String(shihabMsg.shihabJobId || "").trim();
    if (!shihabHasTabSender || mehediTabId < 0 || !shihabDoneJobId || shihabRuntimeState.activeRelayJobOwnerTabById.get(shihabDoneJobId) !== mehediTabId) {
      shihabSendResponse({ ok: false });
      return false;
    }
    mehediAuthenticatedBridgeFetch(
      `/shihab/relay-done?jobId=${encodeURIComponent(shihabDoneJobId)}&ok=${shihabMsg.mehediOk ? "1" : "0"}&error=${encodeURIComponent(String(shihabMsg.shihabError || ""))}`,
      { method: "POST", headers: { "Content-Type": "application/json" }, body: "{}" }
    ).then((r) => shihabSendResponse({ ok: Boolean(r && r.ok) })).catch(() => shihabSendResponse({ ok: false }));
    return true;
  }

  if (shihabMsg.shihabCmd === "shihab_show_desktop_app") {
    mehediCallDesktopBridge("/shihab/show", "POST", {}).then((shihabAck) => {
      shihabSendResponse({ ok: Boolean(shihabAck && shihabAck.ok) });
    }).catch(() => shihabSendResponse({ ok: false }));
    return true;
  }

  if (shihabMsg.shihabCmd === "shihab_get_update_notice") {
    shihabCheckLatestReleaseFromGitHubWeb(false).then((notice) => {
      shihabSendResponse({
        ok: true,
        notice: notice,
        mehediDesktopOnline: shihabRuntimeState.mehediDesktopOnline
      });
    }).catch(() => {
      shihabSendResponse({
        ok: true,
        notice: shihabComputeEffectiveUpdateNotice(null),
        mehediDesktopOnline: shihabRuntimeState.mehediDesktopOnline
      });
    });
    return true;
  }

  if (shihabMsg.shihabCmd === "shihab_open_updater") {
    (async () => {
      try {
        const ack = await mehediCallDesktopBridge("/shihab/open-updater", "POST", {}).catch(() => null);
        if (ack && ack.ok) {
          shihabSendResponse({ ok: true, openedDesktop: true });
          return;
        }
        await shihabEnsureUpdateStateHydrated();
        const notice = shihabComputeEffectiveUpdateNotice(null);
        // Pin strictly to official repository releases URL; ignore caller-supplied latestHtmlUrl from content scripts!
        const shihabCandidateUrl = (isExtensionPage && typeof shihabMsg.latestHtmlUrl === "string" && SHIHAB_PINNED_RELEASE_URL_RX.test(shihabMsg.latestHtmlUrl))
          ? shihabMsg.latestHtmlUrl
          : notice.latestHtmlUrl;
        const targetUrl = (shihabCandidateUrl && SHIHAB_PINNED_RELEASE_URL_RX.test(shihabCandidateUrl))
          ? shihabCandidateUrl
          : SHIHAB_UPDATE_RELEASES_WEB_URL;
        chrome.tabs.create({ url: targetUrl }).catch(() => {});
        shihabSendResponse({ ok: true, openedDesktop: false });
      } catch (_) {
        shihabSendResponse({ ok: false, openedDesktop: false });
      }
    })();
    return true;
  }

  if (shihabMsg.shihabCmd === "shihab_dismiss_update_notice") {
    shihabEnsureUpdateStateHydrated().then(() => {
      const notice = shihabComputeEffectiveUpdateNotice(null);
      const ver = shihabNormalizeVersion(shihabMsg.version || notice.latestVersion || "");
      if (ver && ver !== "0.0.0") {
        shihabRuntimeState.shihabUpdateState.dismissedVersion = ver;
        shihabPersistStoredUpdateState();
        mehediUpdateToolbarBadgeForTab(null);
      }
      shihabSendResponse({ ok: true });
    }).catch(() => shihabSendResponse({ ok: true }));
    return true;
  }

  if (shihabMsg.shihabCmd === "shihab_toggle_integration") {
    mehediCallDesktopBridge("/shihab/toggle", "POST", {}).then(() => {
      return shihabSyncDesktopConfiguration(false);
    }).then((mehediStatus) => {
      shihabSendResponse({ ok: Boolean(mehediStatus && mehediStatus.ok), status: mehediStatus });
    }).catch(() => {
      shihabSendResponse({ ok: false, status: null });
    });
    return true;
  }

  if (shihabMsg.shihabCmd === "shihab_get_servers_state") {
    shihabServersReadyPromise.then(() => {
      shihabSendResponse({
        ok: true,
        activeServerId: shihabRuntimeState.shihabActiveServerId || "local",
        servers: shihabRuntimeState.shihabPairedServers.map((s) => ({
          id: s.id,
          name: s.name,
          baseUrl: s.baseUrl
        }))
      });
    }).catch(() => {
      shihabSendResponse({ ok: true, activeServerId: "local", servers: [] });
    });
    return true;
  }

  if (shihabMsg.shihabCmd === "shihab_set_active_server") {
    shihabServersReadyPromise.then(() => {
      const nextId = String(shihabMsg.serverId || "local");
      const valid = nextId === "local" || shihabRuntimeState.shihabPairedServers.some((s) => s.id === nextId);
      shihabRuntimeState.shihabActiveServerId = valid ? nextId : "local";
      chrome.storage.local.set({ shihabActiveServerId: shihabRuntimeState.shihabActiveServerId }).catch(() => {});
      shihabSendResponse({ ok: true, activeServerId: shihabRuntimeState.shihabActiveServerId });
    }).catch(() => {
      shihabSendResponse({ ok: false, activeServerId: "local" });
    });
    return true;
  }

  if (shihabMsg.shihabCmd === "shihab_pair_remote_server") {
    (async () => {
      const shihabPairCtl = new AbortController();
      const shihabPairTimer = setTimeout(() => shihabPairCtl.abort(), 6000);
      try {
        await shihabServersReadyPromise;
        const rawUrl = String(shihabMsg.baseUrl || "").trim().replace(/\/+$/, "");
        const code = String(shihabMsg.code || "").trim();
        const label = String(shihabMsg.name || "").trim();
        if (!/^https?:\/\/[^/\s]+/i.test(rawUrl) || !code) {
          shihabSendResponse({ ok: false, error: "Valid server URL and 8-digit pairing code required." });
          return;
        }
        const pairResp = await fetch(`${rawUrl}/api/pair`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          signal: shihabPairCtl.signal,
          body: JSON.stringify({ code: code, name: label || "MHS Browser Extension" })
        });
        const pairJson = await pairResp.json().catch(() => null);
        if (!pairResp.ok || !pairJson || !pairJson.ok || !pairJson.token) {
          shihabSendResponse({ ok: false, error: (pairJson && pairJson.error) || `Pairing failed (HTTP ${pairResp.status})` });
          return;
        }
        const srvId = "srv_" + Date.now() + "_" + Math.random().toString(36).slice(2, 7);
        let hostName = rawUrl;
        try { hostName = new URL(rawUrl).host; } catch (_) {}
        const entry = { id: srvId, name: label || hostName, baseUrl: rawUrl, token: pairJson.token };
        shihabRuntimeState.shihabPairedServers = shihabRuntimeState.shihabPairedServers
          .filter((s) => s.baseUrl !== rawUrl)
          .concat([entry]);
        shihabRuntimeState.shihabActiveServerId = srvId;
        await chrome.storage.local.set({
          shihabPairedServers: shihabRuntimeState.shihabPairedServers,
          shihabActiveServerId: srvId
        });
        shihabSendResponse({ ok: true, server: { id: entry.id, name: entry.name, baseUrl: entry.baseUrl } });
      } catch (err) {
        shihabSendResponse({ ok: false, error: (err && err.message) || "Cannot reach remote MDM server." });
      } finally {
        clearTimeout(shihabPairTimer);
      }
    })();
    return true;
  }

  if (shihabMsg.shihabCmd === "shihab_unpair_remote_server") {
    (async () => {
      try {
        await shihabServersReadyPromise;
        const delId = String(shihabMsg.serverId || "");
        const targetSrv = shihabRuntimeState.shihabPairedServers.find((s) => s && s.id === delId) || null;
        if (targetSrv && targetSrv.baseUrl && targetSrv.token) {
          const shihabForgetCtl = new AbortController();
          const shihabForgetTimer = setTimeout(() => shihabForgetCtl.abort(), 2500);
          try {
            const forgetBase = String(targetSrv.baseUrl).replace(/\/+$/, "");
            await fetch(`${forgetBase}/api/forget`, {
              method: "POST",
              headers: {
                "Content-Type": "application/json",
                "Authorization": `Bearer ${targetSrv.token}`
              },
              signal: shihabForgetCtl.signal,
              body: "{}"
            });
          } catch (_) {
            // Best-effort remote revocation; always proceed with local credential deletion.
          } finally {
            clearTimeout(shihabForgetTimer);
          }
        }
        shihabRuntimeState.shihabPairedServers = shihabRuntimeState.shihabPairedServers.filter((s) => s.id !== delId);
        if (shihabRuntimeState.shihabActiveServerId === delId) {
          shihabRuntimeState.shihabActiveServerId = "local";
        }
        chrome.storage.local.set({
          shihabPairedServers: shihabRuntimeState.shihabPairedServers,
          shihabActiveServerId: shihabRuntimeState.shihabActiveServerId
        }).catch(() => {});
        shihabSendResponse({ ok: true, activeServerId: shihabRuntimeState.shihabActiveServerId });
      } catch (_) {
        shihabSendResponse({ ok: false, activeServerId: "local" });
      }
    })();
    return true;
  }

  if (shihabMsg.shihabCmd === "shihab_query_video_info") {
    mehediCallDesktopBridge("/shihab/video-info", "POST", {
      url: String(shihabMsg.url || ""),
      isPlaylist: Boolean(shihabMsg.isPlaylist)
    }, 20000).then((info) => {
      shihabSendResponse(info || { ok: false, error: "Desktop bridge offline" });
    }).catch(() => shihabSendResponse({ ok: false, error: "Query failed" }));
    return true;
  }

  if (shihabMsg.shihabCmd === "mehedi_grab_tab_links" && typeof shihabMsg.mehediTabId === "number") {
    chrome.tabs.sendMessage(shihabMsg.mehediTabId, {
      shihabCmd: "mehedi_collect_page_links",
      mehediSelectionOnly: false
    }).then(async (shihabCol) => {
      if (shihabCol && Array.isArray(shihabCol.shihabLinks) && shihabCol.shihabLinks.length > 0) {
        let shihabExplicitIncog = typeof shihabMsg.shihabIncognito === "boolean" ? shihabMsg.shihabIncognito : undefined;
        if (shihabExplicitIncog === undefined) {
          try {
            const shihabTabObj = await chrome.tabs.get(shihabMsg.mehediTabId);
            if (shihabTabObj && typeof shihabTabObj.incognito === "boolean") {
              shihabExplicitIncog = shihabTabObj.incognito;
            }
          } catch (_) {}
        }
        const shihabBatchIncog = shihabIsTabIncognito(shihabMsg.mehediTabId, shihabExplicitIncog);
        const mehediCookies = await mehediBuildCookieHeaderForUrl(shihabCol.mehediPageUrl || "", shihabBatchIncog, shihabMsg.mehediTabId);
        const shihabBatchPayload = shihabBuildSafeBatchPayload({
          pageUrl: shihabCol.mehediPageUrl || "",
          pageTitle: shihabCol.shihabPageTitle || "",
          cookies: mehediCookies,
          userAgent: navigator.userAgent,
          incognito: Boolean(shihabBatchIncog),
          links: shihabCol.shihabLinks
        });
        const shihabAck = await mehediCallDesktopBridge("/shihab/capture-batch", "POST", shihabBatchPayload);
        if (shihabAck && shihabAck.ok) {
          shihabKickRelayPollerSoon(90000);
        }
        shihabSendResponse({ ok: Boolean(shihabAck && shihabAck.ok), count: shihabBatchPayload.links.length });
      } else {
        shihabSendResponse({ ok: false, count: 0 });
      }
    }).catch(() => shihabSendResponse({ ok: false, count: 0 }));
    return true;
  }

  return false;
});
