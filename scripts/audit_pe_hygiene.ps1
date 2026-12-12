param(
    [string]$BinDir = '',
    [string]$Version = '2.0.1'
)
$ErrorActionPreference = 'Stop'

$repoRoot = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
$resolvedBinDir = if ([string]::IsNullOrWhiteSpace($BinDir)) { Join-Path $repoRoot 'bin' } else { $BinDir }
if (-not (Test-Path -LiteralPath $resolvedBinDir)) {
    throw "Bin directory not found: $resolvedBinDir"
}

$setupPath = Join-Path $resolvedBinDir ("MHS-Download-Manager-Setup-{0}-x64.exe" -f $Version)
if (-not (Test-Path -LiteralPath $setupPath)) {
    $fallbackSetup = Get-ChildItem -LiteralPath $resolvedBinDir -Filter 'MHS-Download-Manager-Setup-*-x64.exe' | Select-Object -First 1
    if (-not $fallbackSetup) {
        throw "Setup EXE not found in $resolvedBinDir"
    }
    $setupPath = $fallbackSetup.FullName
}
$mdmPath = Join-Path $resolvedBinDir 'mdm.exe'
$uninstPath = Join-Path $resolvedBinDir 'Uninstall.exe'

foreach ($p in @($mdmPath, $uninstPath, $setupPath)) {
    if (-not (Test-Path -LiteralPath $p)) {
        throw "Required release binary missing: $p"
    }
}

if (-not ('ShihabPeHygieneAuditor' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;

public sealed class PeAuditRow
{
    public string FileName;
    public long SizeBytes;
    public double TextEntropy;
    public uint HeaderCheckSum;
    public uint ComputedCheckSum;
    public ushort DllCharacteristics;
    public bool HasAsInvoker;
    public bool HasRequireAdmin;
    public bool HasPayloadResource;
    public int DevPathMatches;
    public int ForbiddenMatches;
    public bool IsDebuggerPresentInText;
    public bool IsDebuggerPresentOutsideIat;
    public bool Passed;
    public List<string> Failures = new List<string>();
}

public static class ShihabPeHygieneAuditor
{
    [DllImport("imagehlp.dll", SetLastError = true)]
    private static extern IntPtr CheckSumMappedFile(byte[] baseAddress, uint fileLength, out uint headerSum, out uint checkSum);

    private sealed class PeSection
    {
        public string Name;
        public uint VirtualSize;
        public uint VirtualAddress;
        public uint RawSize;
        public uint RawPtr;
    }

    private sealed class ByteRange
    {
        public int Start;
        public int End;
    }

    private static int RvaToFileOffset(uint rva, List<PeSection> sections)
    {
        for (int i = 0; i < sections.Count; i++)
        {
            PeSection s = sections[i];
            uint span = Math.Max(s.VirtualSize, s.RawSize);
            if (rva >= s.VirtualAddress && rva < s.VirtualAddress + span)
            {
                uint delta = rva - s.VirtualAddress;
                if (delta < s.RawSize)
                {
                    return (int)(s.RawPtr + delta);
                }
            }
        }
        return -1;
    }

    private static double ComputeShannonEntropy(byte[] data, int offset, int length)
    {
        if (length <= 0 || offset < 0 || offset + length > data.Length) return 0.0;
        int[] counts = new int[256];
        for (int i = 0; i < length; i++)
        {
            counts[data[offset + i]]++;
        }
        double entropy = 0.0;
        for (int b = 0; b < 256; b++)
        {
            if (counts[b] == 0) continue;
            double p = (double)counts[b] / (double)length;
            entropy -= p * Math.Log(p, 2.0);
        }
        return entropy;
    }

    private static string ReadResourceName(byte[] bytes, int rsrcBaseOffset, uint nameOffsetOrId)
    {
        if ((nameOffsetOrId & 0x80000000u) == 0)
        {
            return "#" + nameOffsetOrId.ToString();
        }
        int rel = (int)(nameOffsetOrId & 0x7FFFFFFFu);
        int off = rsrcBaseOffset + rel;
        if (off < 0 || off + 2 > bytes.Length) return string.Empty;
        int chars = BitConverter.ToUInt16(bytes, off);
        if (off + 2 + chars * 2 > bytes.Length) return string.Empty;
        return Encoding.Unicode.GetString(bytes, off + 2, chars * 2);
    }

    private static void WalkResourceDir(
        byte[] bytes,
        int rsrcBaseOffset,
        int dirRelOffset,
        List<PeSection> sections,
        int level,
        string typeKey,
        string nameKey,
        ref bool foundManifest,
        ref string manifestXml,
        ref bool foundPayloadResource)
    {
        int dirOff = rsrcBaseOffset + dirRelOffset;
        if (dirOff < 0 || dirOff + 16 > bytes.Length) return;
        ushort namedCount = BitConverter.ToUInt16(bytes, dirOff + 12);
        ushort idCount = BitConverter.ToUInt16(bytes, dirOff + 14);
        int total = namedCount + idCount;
        int entriesOff = dirOff + 16;
        if (entriesOff + total * 8 > bytes.Length) return;

        for (int i = 0; i < total; i++)
        {
            int eOff = entriesOff + i * 8;
            uint nameOrId = BitConverter.ToUInt32(bytes, eOff);
            uint dataOrSub = BitConverter.ToUInt32(bytes, eOff + 4);
            string label = ReadResourceName(bytes, rsrcBaseOffset, nameOrId);

            if (level == 0)
            {
                if ((dataOrSub & 0x80000000u) != 0)
                {
                    WalkResourceDir(bytes, rsrcBaseOffset, (int)(dataOrSub & 0x7FFFFFFFu), sections, 1, label, "", ref foundManifest, ref manifestXml, ref foundPayloadResource);
                }
            }
            else if (level == 1)
            {
                if (typeKey == "#10" && string.Equals(label, "MHS_INSTALL_PAYLOAD", StringComparison.OrdinalIgnoreCase))
                {
                    // Verify child language entry includes LCID 1033 with non-zero data
                    if ((dataOrSub & 0x80000000u) != 0)
                    {
                        WalkResourceDir(bytes, rsrcBaseOffset, (int)(dataOrSub & 0x7FFFFFFFu), sections, 2, typeKey, label, ref foundManifest, ref manifestXml, ref foundPayloadResource);
                    }
                }
                else if (typeKey == "#24" && !foundManifest)
                {
                    if ((dataOrSub & 0x80000000u) != 0)
                    {
                        WalkResourceDir(bytes, rsrcBaseOffset, (int)(dataOrSub & 0x7FFFFFFFu), sections, 2, typeKey, label, ref foundManifest, ref manifestXml, ref foundPayloadResource);
                    }
                }
            }
            else if (level == 2)
            {
                if ((dataOrSub & 0x80000000u) == 0)
                {
                    int dataEntryOff = rsrcBaseOffset + (int)dataOrSub;
                    if (dataEntryOff >= 0 && dataEntryOff + 16 <= bytes.Length)
                    {
                        uint dataRva = BitConverter.ToUInt32(bytes, dataEntryOff);
                        uint dataSize = BitConverter.ToUInt32(bytes, dataEntryOff + 4);
                        int fileOff = RvaToFileOffset(dataRva, sections);
                        if (fileOff >= 0 && dataSize > 0 && fileOff + (long)dataSize <= bytes.Length)
                        {
                            if (typeKey == "#24" && !foundManifest)
                            {
                                foundManifest = true;
                                manifestXml = Encoding.UTF8.GetString(bytes, fileOff, (int)dataSize);
                            }
                            else if (typeKey == "#10" && string.Equals(nameKey, "MHS_INSTALL_PAYLOAD", StringComparison.OrdinalIgnoreCase) && label == "#1033")
                            {
                                foundPayloadResource = true;
                            }
                        }
                    }
                }
            }
        }
    }

    private static List<ByteRange> CollectImportNameRanges(byte[] bytes, uint importDirRva, List<PeSection> sections)
    {
        List<ByteRange> ranges = new List<ByteRange>();
        if (importDirRva == 0) return ranges;
        int descOff = RvaToFileOffset(importDirRva, sections);
        if (descOff < 0) return ranges;

        while (descOff + 20 <= bytes.Length)
        {
            uint iltRva = BitConverter.ToUInt32(bytes, descOff);
            uint nameRva = BitConverter.ToUInt32(bytes, descOff + 12);
            uint iatRva = BitConverter.ToUInt32(bytes, descOff + 16);
            if (iltRva == 0 && nameRva == 0 && iatRva == 0) break;

            uint lookupRva = iltRva != 0 ? iltRva : iatRva;
            int lookupOff = RvaToFileOffset(lookupRva, sections);
            if (lookupOff >= 0)
            {
                while (lookupOff + 8 <= bytes.Length)
                {
                    ulong entry = BitConverter.ToUInt64(bytes, lookupOff);
                    if (entry == 0) break;
                    if ((entry & 0x8000000000000000UL) == 0)
                    {
                        uint hintNameRva = (uint)(entry & 0x7FFFFFFFUL);
                        int hnOff = RvaToFileOffset(hintNameRva, sections);
                        if (hnOff >= 0 && hnOff + 2 < bytes.Length)
                        {
                            int nameStart = hnOff + 2;
                            int nameEnd = nameStart;
                            while (nameEnd < bytes.Length && bytes[nameEnd] != 0) nameEnd++;
                            ByteRange r = new ByteRange();
                            r.Start = nameStart;
                            r.End = nameEnd;
                            ranges.Add(r);
                        }
                    }
                    lookupOff += 8;
                }
            }
            descOff += 20;
        }
        return ranges;
    }

    private static bool IsWithinRanges(int offset, int len, List<ByteRange> ranges)
    {
        int end = offset + len;
        for (int i = 0; i < ranges.Count; i++)
        {
            if (offset >= ranges[i].Start && end <= ranges[i].End)
            {
                return true;
            }
        }
        return false;
    }

    private static bool ContainsCi(string haystack, string needle)
    {
        return haystack.IndexOf(needle, StringComparison.OrdinalIgnoreCase) >= 0;
    }

    public static PeAuditRow AuditBinary(string path, bool expectPayloadResource, bool forbidPayloadResource, long maxSizeBytes)
    {
        PeAuditRow row = new PeAuditRow();
        row.FileName = Path.GetFileName(path);

        byte[] bytes = File.ReadAllBytes(path);
        row.SizeBytes = bytes.Length;
        if (bytes.Length < 0x100 || bytes[0] != (byte)'M' || bytes[1] != (byte)'Z')
        {
            row.Failures.Add("Not a valid MZ/PE executable.");
            return row;
        }

        int peOff = BitConverter.ToInt32(bytes, 0x3C);
        if (peOff <= 0 || peOff + 24 + 240 > bytes.Length ||
            bytes[peOff] != (byte)'P' || bytes[peOff + 1] != (byte)'E' ||
            bytes[peOff + 2] != 0 || bytes[peOff + 3] != 0)
        {
            row.Failures.Add("Invalid PE header.");
            return row;
        }

        ushort numSec = BitConverter.ToUInt16(bytes, peOff + 6);
        ushort optSize = BitConverter.ToUInt16(bytes, peOff + 20);
        int optOff = peOff + 24;
        ushort magic = BitConverter.ToUInt16(bytes, optOff);
        if (magic != 0x020B)
        {
            row.Failures.Add(string.Format("Expected PE32+ x64 magic 0x020B, got 0x{0:X4}.", magic));
        }

        ushort majorSubsys = BitConverter.ToUInt16(bytes, optOff + 48);
        ushort subsystem = BitConverter.ToUInt16(bytes, optOff + 68);
        row.DllCharacteristics = BitConverter.ToUInt16(bytes, optOff + 70);
        row.HeaderCheckSum = BitConverter.ToUInt32(bytes, optOff + 64);

        if (subsystem != 2 || majorSubsys < 6)
        {
            row.Failures.Add(string.Format("Expected Windows GUI subsystem >= 6.0, got subsys={0} major={1}.", subsystem, majorSubsys));
        }
        if ((row.DllCharacteristics & 0x0040) == 0) row.Failures.Add("Missing DYNAMIC_BASE (0x0040).");
        if ((row.DllCharacteristics & 0x0100) == 0) row.Failures.Add("Missing NX_COMPAT (0x0100).");
        if ((row.DllCharacteristics & 0x0020) == 0) row.Failures.Add("Missing HIGH_ENTROPY_VA (0x0020).");

        uint headerSumIgn;
        uint computedSum;
        IntPtr ntHdr = CheckSumMappedFile(bytes, (uint)bytes.Length, out headerSumIgn, out computedSum);
        row.ComputedCheckSum = computedSum;
        if (ntHdr == IntPtr.Zero || row.HeaderCheckSum == 0 || row.HeaderCheckSum != computedSum)
        {
            row.Failures.Add(string.Format("PE CheckSum mismatch/zero (header=0x{0:X8}, computed=0x{1:X8}).", row.HeaderCheckSum, computedSum));
        }

        List<PeSection> sections = new List<PeSection>(numSec);
        int secOff = optOff + optSize;
        PeSection textSec = null;
        PeSection rsrcSec = null;
        for (int i = 0; i < numSec; i++)
        {
            int s = secOff + i * 40;
            if (s + 40 > bytes.Length) break;
            PeSection sec = new PeSection();
            sec.Name = Encoding.ASCII.GetString(bytes, s, 8).TrimEnd('\0');
            sec.VirtualSize = BitConverter.ToUInt32(bytes, s + 8);
            sec.VirtualAddress = BitConverter.ToUInt32(bytes, s + 12);
            sec.RawSize = BitConverter.ToUInt32(bytes, s + 16);
            sec.RawPtr = BitConverter.ToUInt32(bytes, s + 20);
            sections.Add(sec);
            if (sec.Name == ".text") textSec = sec;
            if (sec.Name == ".rsrc") rsrcSec = sec;
        }

        if (textSec == null)
        {
            row.Failures.Add("Missing .text section.");
        }
        else
        {
            int len = textSec.RawPtr < (uint)bytes.Length
                ? (int)Math.Min((long)textSec.RawSize, (long)bytes.Length - textSec.RawPtr)
                : 0;
            if (len <= 0)
            {
                row.Failures.Add(".text section has zero or out-of-bounds raw length.");
            }
            else
            {
                row.TextEntropy = ComputeShannonEntropy(bytes, (int)textSec.RawPtr, len);
                if (row.TextEntropy >= 6.5)
                {
                    row.Failures.Add(string.Format(".text Shannon entropy {0:F4} >= 6.5000.", row.TextEntropy));
                }
            }
        }

        bool foundManifest = false;
        string manifestXml = string.Empty;
        bool foundPayloadRes = false;
        if (rsrcSec == null)
        {
            row.Failures.Add("Missing .rsrc section.");
        }
        else
        {
            WalkResourceDir(bytes, (int)rsrcSec.RawPtr, 0, sections, 0, "", "", ref foundManifest, ref manifestXml, ref foundPayloadRes);
            if (!foundManifest)
            {
                row.Failures.Add("Missing RT_MANIFEST in .rsrc.");
            }
            else
            {
                row.HasAsInvoker = manifestXml.IndexOf("level=\"asInvoker\"", StringComparison.OrdinalIgnoreCase) >= 0;
                row.HasRequireAdmin = manifestXml.IndexOf("requireAdministrator", StringComparison.OrdinalIgnoreCase) >= 0;
                if (!row.HasAsInvoker || row.HasRequireAdmin)
                {
                    row.Failures.Add("Manifest must enforce level=\"asInvoker\" and never requireAdministrator.");
                }
            }
        }

        row.HasPayloadResource = foundPayloadRes;
        if (expectPayloadResource && !foundPayloadRes)
        {
            row.Failures.Add("Missing RT_RCDATA \"MHS_INSTALL_PAYLOAD\" (LCID 1033) in .rsrc.");
        }
        if (forbidPayloadResource && foundPayloadRes)
        {
            row.Failures.Add("Uninstall.exe must NOT contain MHS_INSTALL_PAYLOAD.");
        }

        if (maxSizeBytes > 0 && row.SizeBytes >= maxSizeBytes)
        {
            row.Failures.Add(string.Format("Binary size {0} bytes exceeds limit {1} bytes.", row.SizeBytes, maxSizeBytes));
        }

        string ascii = Encoding.GetEncoding(28591).GetString(bytes);
        string u16 = Encoding.Unicode.GetString(bytes);
        string u16Odd = bytes.Length > 1 ? Encoding.Unicode.GetString(bytes, 1, bytes.Length - 1) : string.Empty;

        string[] devPaths = new[] { @"C:\Users\", @"D:\xampp\", @"\Shihab\" };
        for (int i = 0; i < devPaths.Length; i++)
        {
            if (ContainsCi(ascii, devPaths[i]) || ContainsCi(u16, devPaths[i]) || ContainsCi(u16Odd, devPaths[i]))
            {
                row.DevPathMatches++;
                row.Failures.Add("Dev machine path leaked: " + devPaths[i]);
            }
        }

        string[] forbidden = new[]
        {
            "cmd.exe /c",
            "powershell.exe",
            "powershell",
            "WScript.Shell",
            "VirtualAllocEx",
            "WriteProcessMemory",
            "CreateRemoteThread",
            "NtUnmapViewOfSection",
            "CreateProcessWithTokenW"
        };
        for (int i = 0; i < forbidden.Length; i++)
        {
            if (ContainsCi(ascii, forbidden[i]) || ContainsCi(u16, forbidden[i]) || ContainsCi(u16Odd, forbidden[i]))
            {
                row.ForbiddenMatches++;
                row.Failures.Add("Forbidden SEC-11 string present: " + forbidden[i]);
            }
        }

        // Verify IsDebuggerPresent never appears in .text and any occurrence in the file
        // is strictly an IMAGE_IMPORT_BY_NAME entry in the PE Import Table (from static MSVC CRT).
        if (textSec != null && textSec.RawPtr < (uint)bytes.Length)
        {
            int tLen = (int)Math.Min((long)textSec.RawSize, (long)bytes.Length - textSec.RawPtr);
            if (tLen > 0)
            {
                string textAscii = Encoding.GetEncoding(28591).GetString(bytes, (int)textSec.RawPtr, tLen);
                string textU16 = Encoding.Unicode.GetString(bytes, (int)textSec.RawPtr, tLen);
                string textU16Odd = tLen > 1 ? Encoding.Unicode.GetString(bytes, (int)textSec.RawPtr + 1, tLen - 1) : string.Empty;
                if (ContainsCi(textAscii, "IsDebuggerPresent") || ContainsCi(textU16, "IsDebuggerPresent") || ContainsCi(textU16Odd, "IsDebuggerPresent"))
                {
                    row.IsDebuggerPresentInText = true;
                    row.Failures.Add("IsDebuggerPresent found inside .text.");
                }
            }
        }

        uint importDirRva = BitConverter.ToUInt32(bytes, optOff + 112 + 8);
        List<ByteRange> iatNameRanges = CollectImportNameRanges(bytes, importDirRva, sections);

        int searchPos = 0;
        string dbgNeedle = "IsDebuggerPresent";
        while (true)
        {
            int idx = ascii.IndexOf(dbgNeedle, searchPos, StringComparison.OrdinalIgnoreCase);
            if (idx < 0) break;
            if (!IsWithinRanges(idx, dbgNeedle.Length, iatNameRanges))
            {
                row.IsDebuggerPresentOutsideIat = true;
                row.Failures.Add(string.Format("IsDebuggerPresent found outside PE Import Name Table at offset 0x{0:X}.", idx));
                break;
            }
            searchPos = idx + dbgNeedle.Length;
        }
        if (ContainsCi(u16, dbgNeedle) || ContainsCi(u16Odd, dbgNeedle))
        {
            row.IsDebuggerPresentOutsideIat = true;
            row.Failures.Add("UTF-16 IsDebuggerPresent string found in binary.");
        }

        row.Passed = (row.Failures.Count == 0);
        return row;
    }
}
'@
}

$rows = @(
    [ShihabPeHygieneAuditor]::AuditBinary($mdmPath, $false, $false, 0),
    [ShihabPeHygieneAuditor]::AuditBinary($uninstPath, $false, $true, 450 * 1024),
    [ShihabPeHygieneAuditor]::AuditBinary($setupPath, $true, $false, 0)
)

$uninstRow = $rows[1]
$setupRow = $rows[2]
if ($uninstRow.SizeBytes -ge $setupRow.SizeBytes) {
    $uninstRow.Failures.Add(("Uninstall.exe ({0} B) must be strictly smaller than Setup.exe ({1} B)." -f $uninstRow.SizeBytes, $setupRow.SizeBytes))
    $uninstRow.Passed = $false
}

Write-Output ""
Write-Output "=== MHS Download Manager SEC-11 PE Hygiene Audit ==="
Write-Output ("{0,-42} {1,10} {2,9} {3,10} {4,8} {5,9} {6,8} {7,9} {8,6}" -f "Binary", "Size(B)", "Entropy", "CheckSum", "DllChar", "Manifest", "DevPath", "Forbid", "Status")
Write-Output ("-" * 118)

$allPassed = $true
foreach ($r in $rows) {
    $status = if ($r.Passed) { "PASS" } else { $allPassed = $false; "FAIL" }
    $man = if ($r.HasAsInvoker -and -not $r.HasRequireAdmin) { "asInvoker" } else { "INVALID" }
    Write-Output ("{0,-42} {1,10} {2,9:F4} 0x{3:X8}   0x{4:X4} {5,9} {6,8} {7,9} {8,6}" -f `
        $r.FileName, $r.SizeBytes, $r.TextEntropy, $r.HeaderCheckSum, $r.DllCharacteristics, $man, $r.DevPathMatches, $r.ForbiddenMatches, $status)
}
Write-Output ""

if (-not $allPassed) {
    foreach ($r in $rows) {
        if (-not $r.Passed) {
            Write-Error ("PE HYGIENE FAILURE [{0}]: {1}" -f $r.FileName, ($r.Failures -join " | "))
        }
    }
    exit 1
}

Write-Output "ALL SEC-11 PE HYGIENE CHECKS PASSED."
exit 0
