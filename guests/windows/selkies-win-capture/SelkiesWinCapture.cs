// SPDX-License-Identifier: Apache-2.0
//
// SelkiesWinCapture - Windows guest DXGI Desktop Duplication capture daemon for selkies-qemu.
//
// Captures one Windows output (by default the MikeTheTech Virtual Display Driver / highest-Hz
// output) at up to 240 fps using DXGI Desktop Duplication, compresses only the dirty regions as
// raw LZ4 blocks and streams them to the selkies-qemu FASTFRAME sidecar using the SQFF v1 wire
// protocol, or publishes them directly into an SQSH v1 ivshmem mapping (see src/fastframe.rs).
//
// Build (no SDK, no NuGet, no external DLLs - Windows' built-in C# 5 compiler):
//   C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe /target:exe /optimize+ /unsafe+
//       /platform:x64 /out:SelkiesWinCapture.exe SelkiesWinCapture.cs
//
// LANGUAGE NOTE: this file must stay strictly C# 5.0 (no string interpolation, no ?. , no nameof,
// no expression-bodied members, no out-var, no auto-property initializers, no exception filters).
//
// COM is called directly through vtables (Marshal.GetDelegateForFunctionPointer). Every slot index
// and every struct layout below is annotated with its derivation from the Windows SDK headers
// (dxgi.h, dxgi1_2.h, d3d11.h, wingdi.h, setupapi.h) and Red Hat ivshmem/Public.h, then re-checked
// at runtime by --self-test.

using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Runtime;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
using System.Threading.Tasks;

namespace SelkiesQemu.WinCapture
{
    // =============================================================================================
    // SQFF v1 wire protocol (must match src/fastframe.rs byte-for-byte)
    // =============================================================================================
    //
    //  off size field
    //    0    4 magic "SQFF" (0x53 0x51 0x46 0x46)
    //    4    1 version = 1
    //    5    1 msg_type
    //    6    1 console_idx
    //    7    1 flags
    //    8    4 width        (u32 LE)
    //   12    4 height       (u32 LE)
    //   16    4 stride       (u32 LE)
    //   20    4 seq          (u32 LE)
    //   24    4 payload_len  (u32 LE)
    //   28    4 rect_count   (u32 LE)
    //
    // FrameLz4Tiles payload: rect_count x { [x u32][y u32][w u32][h u32][comp_len u32] data[comp_len] }
    internal static unsafe class Sqff
    {
        public const int HeaderSize = 32;
        public const int TileHeaderSize = 20;
        public const byte Version = 1;

        public const byte MsgFrameRawBgra = 1;
        public const byte MsgFrameLz4Tiles = 2;
        public const byte MsgClipboardText = 3;
        public const byte MsgClipboardPng = 4;
        public const byte MsgAudioOutPcm48k = 5;
        public const byte MsgAudioInPcm48k = 6;
        public const byte MsgResizeCmd = 7;
        public const byte MsgHeartbeat = 8;

        public const byte FlagKeyframe = 0x01;
        public const byte FlagRawTiles = 0x02;
        public const byte FlagRelease = 0x80;

        /// <summary>Largest inbound payload we are willing to skip over before declaring the stream corrupt.</summary>
        public const uint MaxInboundPayload = 64u * 1024u * 1024u;

        /// <summary>Sidecar per-message frame payload cap (fastframe.rs MAX_FRAME_BYTES); larger frames
        /// make the sidecar drop the connection, so they are never sent.</summary>
        public const int MaxFramePayload = 64 * 1024 * 1024;

        /// <summary>Sidecar dimension cap (fastframe.rs MAX_DIM).</summary>
        public const int MaxDim = 8192;

        public static bool IsValidResize(uint width, uint height)
        {
            return width >= 64 && height >= 64 && width <= MaxDim && height <= MaxDim;
        }

        public static void WriteHeader(byte* p, byte msgType, byte consoleIdx, byte flags,
            uint width, uint height, uint stride, uint seq, uint payloadLen, uint rectCount)
        {
            p[0] = 0x53; p[1] = 0x51; p[2] = 0x46; p[3] = 0x46;
            p[4] = Version;
            p[5] = msgType;
            p[6] = consoleIdx;
            p[7] = flags;
            PutU32(p + 8, width);
            PutU32(p + 12, height);
            PutU32(p + 16, stride);
            PutU32(p + 20, seq);
            PutU32(p + 24, payloadLen);
            PutU32(p + 28, rectCount);
        }

        public static void PutU32(byte* p, uint v)
        {
            p[0] = (byte)v;
            p[1] = (byte)(v >> 8);
            p[2] = (byte)(v >> 16);
            p[3] = (byte)(v >> 24);
        }

        public static uint GetU32(byte[] b, int o)
        {
            return (uint)b[o] | ((uint)b[o + 1] << 8) | ((uint)b[o + 2] << 16) | ((uint)b[o + 3] << 24);
        }

        public static bool HasMagic(byte[] b)
        {
            return b[0] == 0x53 && b[1] == 0x51 && b[2] == 0x46 && b[3] == 0x46;
        }
    }

    // =============================================================================================
    // Logging
    // =============================================================================================
    internal sealed class LogWriter : IDisposable
    {
        readonly object gate = new object();
        readonly string path;
        readonly long maxBytes;
        readonly int maxBackups;
        FileStream stream;

        public LogWriter(string path, long maxBytes, int maxBackups)
        {
            if (string.IsNullOrEmpty(path)) throw new ArgumentException("log path must not be empty", "path");
            if (maxBytes <= 0) throw new ArgumentOutOfRangeException("maxBytes");
            if (maxBackups < 0) throw new ArgumentOutOfRangeException("maxBackups");
            this.path = Path.GetFullPath(path);
            this.maxBytes = maxBytes;
            this.maxBackups = maxBackups;
            string parent = Path.GetDirectoryName(this.path);
            if (!string.IsNullOrEmpty(parent)) Directory.CreateDirectory(parent);
            OpenActive();
        }

        void OpenActive()
        {
            stream = new FileStream(path, FileMode.Append, FileAccess.Write, FileShare.Read);
        }

        public void WriteLine(string msg)
        {
            string line = "[" + DateTime.Now.ToString("yyyy-MM-dd HH:mm:ss.fff") + "] " + msg;
            byte[] data = Encoding.UTF8.GetBytes(line + Environment.NewLine);
            lock (gate)
            {
                if (stream == null) throw new ObjectDisposedException("LogWriter");
                if (stream.Length > 0 && (stream.Length >= maxBytes || data.LongLength > maxBytes - stream.Length))
                    Rotate();
                stream.Write(data, 0, data.Length);
                stream.Flush();
            }
        }

        void Rotate()
        {
            stream.Dispose();
            stream = null;
            for (int i = maxBackups - 1; i >= 1; i--)
            {
                string source = path + "." + i;
                if (!File.Exists(source)) continue;
                string destination = path + "." + (i + 1);
                if (File.Exists(destination)) File.Delete(destination);
                File.Move(source, destination);
            }
            if (maxBackups > 0)
            {
                string first = path + ".1";
                if (File.Exists(first)) File.Delete(first);
                if (File.Exists(path)) File.Move(path, first);
            }
            else if (File.Exists(path))
            {
                File.Delete(path);
            }
            OpenActive();
        }

        public void Dispose()
        {
            lock (gate)
            {
                if (stream != null)
                {
                    stream.Dispose();
                    stream = null;
                }
            }
        }
    }

    internal static class Log
    {
        const long DefaultMaxBytes = 5L * 1024L * 1024L;
        const int DefaultMaxBackups = 2;
        static readonly object Gate = new object();
        static LogWriter writer;

        public static void Open(string path)
        {
            lock (Gate)
            {
                if (writer != null) writer.Dispose();
                writer = new LogWriter(path, DefaultMaxBytes, DefaultMaxBackups);
            }
        }

        public static void Close()
        {
            lock (Gate)
            {
                if (writer != null)
                {
                    writer.Dispose();
                    writer = null;
                }
            }
        }

        public static void Info(string fmt, params object[] args)
        {
            string msg = (args == null || args.Length == 0) ? fmt : string.Format(fmt, args);
            lock (Gate)
            {
                Console.WriteLine(DateTime.Now.ToString("HH:mm:ss.fff") + " " + msg);
                if (writer == null) return;
                try
                {
                    writer.WriteLine(msg);
                }
                catch (Exception e)
                {
                    Console.Error.WriteLine("log-file write failed; file logging disabled: " + e.Message);
                    writer.Dispose();
                    writer = null;
                }
            }
        }

        public static string Hr(int hr)
        {
            return "0x" + hr.ToString("X8");
        }
    }

    // =============================================================================================
    // Command line
    // =============================================================================================
    internal sealed class Options
    {
        public string Host = "127.0.0.1";
        public int Port = 19120;
        public int Fps = 120;
        public string Output = "auto";
        public int ConsoleIdx = 0;
        public bool Lz4 = true;
        public int StatsInterval = 5;
        public bool Ivshmem;
        public bool HostSpecified;
        public string ShmFile;
        public string LogFile;
        public bool SelfTest;
        public bool Check;
        public bool Version;
        public bool Help;

        public const string Usage =
            "SelkiesWinCapture - DXGI Desktop Duplication -> SQFF v1 fast-frame streamer\n" +
            "\n" +
            "Usage: SelkiesWinCapture.exe [options]\n" +
            "  --host <host>            sidecar host to connect to          (default 127.0.0.1)\n" +
            "  --port <port>            sidecar TCP port                    (default 19120)\n" +
            "  --fps <1..240>           capture rate cap                    (default 120)\n" +
            "  --output <auto|N|name>   output: auto (VDD / highest Hz), flat index N,\n" +
            "                           or name such as DISPLAY2            (default auto)\n" +
            "  --console <0..255>       SQFF console_idx                    (default 0)\n" +
            "  --lz4 | --raw            dirty-rect LZ4 tiles or raw BGRA    (default --lz4)\n" +
            "  --ivshmem                publish zero-copy SQSH frames through ivshmem\n" +
            "  --shm-file <path>        use a pre-sized memory-mapped file with --ivshmem\n" +
            "  --log-file <path>        also log to a file, rotated at 5 MiB with 2 backups\n" +
            "  --stats-interval <sec>   stats period, 0 disables            (default 5)\n" +
            "  --check                  run non-destructive preflight diagnostics and exit\n" +
            "  --self-test              run built-in tests and exit 0 on pass\n" +
            "  --version                print version information and exit\n" +
            "  --help                   show this help\n" +
            "\n" +
            "With --ivshmem, omit --host for standalone operation with no TCP socket. An explicit\n" +
            "--host enables a control-only resize/heartbeat connection; --lz4/--raw affect TCP pixels only.\n";

        public static bool TryParse(string[] args, out Options o, out string error)
        {
            o = new Options();
            error = null;
            for (int i = 0; i < args.Length; i++)
            {
                string a = args[i];
                string val = null;
                int eq = a.IndexOf('=');
                if (a.StartsWith("--", StringComparison.Ordinal) && eq > 2)
                {
                    val = a.Substring(eq + 1);
                    a = a.Substring(0, eq);
                }
                switch (a.ToLowerInvariant())
                {
                    case "--help":
                    case "-h":
                    case "/?":
                        o.Help = true;
                        break;
                    case "--self-test":
                        o.SelfTest = true;
                        break;
                    case "--check":
                        o.Check = true;
                        break;
                    case "--version":
                        o.Version = true;
                        break;
                    case "--lz4":
                        o.Lz4 = true;
                        break;
                    case "--raw":
                        o.Lz4 = false;
                        break;
                    case "--ivshmem":
                        o.Ivshmem = true;
                        break;
                    case "--shm-file":
                        if (!TakeValue(args, ref i, ref val, a, out error)) return false;
                        if (val.Length == 0) { error = "--shm-file must not be empty"; return false; }
                        o.ShmFile = val;
                        break;
                    case "--log-file":
                        if (!TakeValue(args, ref i, ref val, a, out error)) return false;
                        if (val.Length == 0) { error = "--log-file must not be empty"; return false; }
                        o.LogFile = val;
                        break;
                    case "--host":
                        if (!TakeValue(args, ref i, ref val, a, out error)) return false;
                        if (val.Length == 0) { error = "--host must not be empty"; return false; }
                        o.Host = val;
                        o.HostSpecified = true;
                        break;
                    case "--port":
                        if (!TakeInt(args, ref i, ref val, a, 1, 65535, out o.Port, out error)) return false;
                        break;
                    case "--fps":
                        if (!TakeInt(args, ref i, ref val, a, 1, 240, out o.Fps, out error)) return false;
                        break;
                    case "--console":
                        if (!TakeInt(args, ref i, ref val, a, 0, 255, out o.ConsoleIdx, out error)) return false;
                        break;
                    case "--stats-interval":
                        if (!TakeInt(args, ref i, ref val, a, 0, 3600, out o.StatsInterval, out error)) return false;
                        break;
                    case "--output":
                        if (!TakeValue(args, ref i, ref val, a, out error)) return false;
                        if (val.Length == 0) { error = "--output must not be empty"; return false; }
                        o.Output = val;
                        break;
                    default:
                        error = "unknown argument: " + args[i];
                        return false;
                }
            }
            if (o.ShmFile != null && !o.Ivshmem)
            {
                error = "--shm-file requires --ivshmem";
                return false;
            }
            return true;
        }

        static bool TakeValue(string[] args, ref int i, ref string val, string name, out string error)
        {
            error = null;
            if (val != null) return true;
            if (i + 1 >= args.Length)
            {
                error = name + " requires a value";
                return false;
            }
            val = args[++i];
            return true;
        }

        static bool TakeInt(string[] args, ref int i, ref string val, string name, int min, int max,
            out int result, out string error)
        {
            result = 0;
            if (!TakeValue(args, ref i, ref val, name, out error)) return false;
            int v;
            if (!int.TryParse(val, out v) || v < min || v > max)
            {
                error = name + " must be an integer in " + min + ".." + max;
                return false;
            }
            result = v;
            return true;
        }
    }

    // =============================================================================================
    // LZ4 raw block encoder (standard LZ4 block format, greedy, 64K-entry hash table)
    // =============================================================================================
    //
    // Sequence = token | [literal length ext] | literals | offset (u16 LE) | [match length ext]
    // token high nibble = literal length (15 => extended with 255-runs), low nibble = matchlen - 4.
    // Spec end-of-block rules honoured exactly:
    //   * the last 5 bytes are always literals              (LASTLITERALS = 5)
    //   * the last match starts >= 12 bytes before the end  (MFLIMIT = 12)
    //   * inputs shorter than 13 bytes are emitted as one literal run
    //   * the final sequence is literals only (no offset).
    internal sealed unsafe class Lz4Encoder
    {
        public const int HashLog = 16;
        public const int HashSize = 1 << HashLog;      // 65536 entries
        public const int MinMatch = 4;
        public const int MfLimit = 12;
        public const int LastLiterals = 5;
        public const int MinLength = MfLimit + 1;
        public const int MaxDistance = 65535;

        static readonly byte[] DeBruijn = BuildDeBruijn();

        // Table stores (position + generation). Entries written by earlier calls are always below the
        // current generation, so the table never needs clearing between tiles.
        readonly int[] table = new int[HashSize];
        int generation = 1;

        public static int MaxCompressedSize(int n)
        {
            return n + n / 255 + 16;
        }

        static byte[] BuildDeBruijn()
        {
            byte[] t = new byte[64];
            for (int i = 0; i < 64; i++)
                t[(int)(((1UL << i) * 0x03F79D71B4CB0A89UL) >> 58)] = (byte)i;
            return t;
        }

        static int TrailingZeroBytes(ulong v)
        {
            ulong lowest = v & (ulong)(-(long)v);
            return DeBruijn[(int)((lowest * 0x03F79D71B4CB0A89UL) >> 58)] >> 3;
        }

        /// <summary>Compress n bytes at src into dst; dstCap must be >= MaxCompressedSize(n).</summary>
        public int Compress(byte* src, int n, byte* dst, int dstCap)
        {
            if (n < 0 || dstCap < MaxCompressedSize(n))
                throw new ArgumentException("LZ4 destination too small");

            if ((long)generation + n + 1 >= int.MaxValue)
            {
                Array.Clear(table, 0, table.Length);
                generation = 1;
            }
            int gen = generation;
            generation += n + 1;

            byte* op = dst;
            int anchor = 0;

            if (n >= MinLength)
            {
                int mflimit = n - MfLimit;          // last allowed match start (inclusive)
                int matchLimit = n - LastLiterals;  // matches must end at or before this position
                fixed (int* ht = table)
                {
                    int ip = 0;
                    while (ip <= mflimit)
                    {
                        uint seq = *(uint*)(src + ip);
                        int h = (int)((seq * 2654435761u) >> (32 - HashLog));
                        int cand = ht[h] - gen;
                        ht[h] = ip + gen;

                        if (cand >= 0 && ip - cand <= MaxDistance && *(uint*)(src + cand) == seq)
                        {
                            // extend backwards into the pending literals
                            while (ip > anchor && cand > 0 && src[ip - 1] == src[cand - 1])
                            {
                                ip--;
                                cand--;
                            }
                            int len = MinMatch + CountMatch(src, ip + MinMatch, cand + MinMatch, matchLimit);
                            op = WriteSequence(op, src + anchor, ip - anchor, ip - cand, len);
                            ip += len;
                            anchor = ip;
                            // prime the table with a position inside the match (as the reference does)
                            int p2 = ip - 2;
                            uint s2 = *(uint*)(src + p2);
                            ht[(int)((s2 * 2654435761u) >> (32 - HashLog))] = p2 + gen;
                            continue;
                        }
                        ip += 1 + ((ip - anchor) >> 6);   // accelerate over incompressible data
                    }
                }
            }

            // last literals
            int lastRun = n - anchor;
            byte* token = op++;
            if (lastRun >= 15)
            {
                *token = 15 << 4;
                op = WriteLength(op, lastRun - 15);
            }
            else
            {
                *token = (byte)(lastRun << 4);
            }
            if (lastRun > 0)
                Buffer.MemoryCopy(src + anchor, op, lastRun, lastRun);
            op += lastRun;
            return (int)(op - dst);
        }

        static int CountMatch(byte* s, int p, int q, int limit)
        {
            int start = p;
            while (p + 8 <= limit)
            {
                ulong diff = *(ulong*)(s + p) ^ *(ulong*)(s + q);
                if (diff != 0)
                    return p - start + TrailingZeroBytes(diff);
                p += 8;
                q += 8;
            }
            while (p < limit && s[p] == s[q])
            {
                p++;
                q++;
            }
            return p - start;
        }

        static byte* WriteSequence(byte* op, byte* lit, int litLen, int offset, int matchLen)
        {
            byte* token = op++;
            int t;
            if (litLen >= 15)
            {
                t = 15 << 4;
                op = WriteLength(op, litLen - 15);
            }
            else
            {
                t = litLen << 4;
            }
            if (litLen > 0)
            {
                Buffer.MemoryCopy(lit, op, litLen, litLen);
                op += litLen;
            }
            op[0] = (byte)offset;
            op[1] = (byte)(offset >> 8);
            op += 2;
            int ml = matchLen - MinMatch;
            if (ml >= 15)
            {
                t |= 15;
                op = WriteLength(op, ml - 15);
            }
            else
            {
                t |= ml;
            }
            *token = (byte)t;
            return op;
        }

        static byte* WriteLength(byte* op, int v)
        {
            while (v >= 255)
            {
                *op++ = 255;
                v -= 255;
            }
            *op++ = (byte)v;
            return op;
        }
    }

    // =============================================================================================
    // LZ4 raw block decoder (self-test only). Fully bounds-checked; optional strict spec check.
    // =============================================================================================
    internal static unsafe class Lz4Decoder
    {
        /// <summary>Returns decoded size, or -1 on malformed input. If strict, also enforces the
        /// end-of-block rules (last match starts >= 12 bytes before end, last 5 bytes are literals).</summary>
        public static int Decompress(byte* src, int n, byte* dst, int cap, bool strict)
        {
            int ip = 0, op = 0;
            int lastMatchStart = -1, lastMatchEnd = 0;
            while (true)
            {
                if (ip >= n) return -1;
                int token = src[ip++];
                int lit = token >> 4;
                if (lit == 15)
                {
                    int b;
                    do
                    {
                        if (ip >= n) return -1;
                        b = src[ip++];
                        lit += b;
                    } while (b == 255);
                }
                if (lit > n - ip || lit > cap - op) return -1;
                for (int i = 0; i < lit; i++) dst[op + i] = src[ip + i];
                ip += lit;
                op += lit;
                if (ip == n) break;   // final literal-only sequence

                if (n - ip < 2) return -1;
                int offset = src[ip] | (src[ip + 1] << 8);
                ip += 2;
                if (offset == 0 || offset > op) return -1;
                int ml = token & 15;
                if (ml == 15)
                {
                    int b;
                    do
                    {
                        if (ip >= n) return -1;
                        b = src[ip++];
                        ml += b;
                    } while (b == 255);
                }
                ml += 4;
                if (ml > cap - op) return -1;
                lastMatchStart = op;
                byte* d = dst + op;
                byte* s = d - offset;
                for (int i = 0; i < ml; i++) d[i] = s[i];   // byte-wise: overlap-safe (RLE)
                op += ml;
                lastMatchEnd = op;
            }
            if (strict && lastMatchStart >= 0)
            {
                if (lastMatchStart > op - Lz4Encoder.MfLimit) return -1;
                if (lastMatchEnd > op - Lz4Encoder.LastLiterals) return -1;
            }
            return op;
        }
    }

    // =============================================================================================
    // Dirty rectangles
    // =============================================================================================
    internal sealed class RectList
    {
        public int[] X0, Y0, X1, Y1;   // half-open [x0,x1) x [y0,y1)
        public int Count;

        public RectList(int capacity)
        {
            X0 = new int[capacity];
            Y0 = new int[capacity];
            X1 = new int[capacity];
            Y1 = new int[capacity];
        }

        public void Clear()
        {
            Count = 0;
        }

        public void Add(int x0, int y0, int x1, int y1)
        {
            if (Count == X0.Length)
            {
                int n = X0.Length * 2;
                Array.Resize(ref X0, n);
                Array.Resize(ref Y0, n);
                Array.Resize(ref X1, n);
                Array.Resize(ref Y1, n);
            }
            X0[Count] = x0;
            Y0[Count] = y0;
            X1[Count] = x1;
            Y1[Count] = y1;
            Count++;
        }

        public long Area(int i)
        {
            return (long)(X1[i] - X0[i]) * (Y1[i] - Y0[i]);
        }

        public void RemoveAtSwap(int i)
        {
            int last = --Count;
            X0[i] = X0[last];
            Y0[i] = Y0[last];
            X1[i] = X1[last];
            Y1[i] = Y1[last];
        }
    }

    internal static class RectMerger
    {
        public const int MaxRects = 64;
        public const int MaxPreciseInput = 256;   // beyond this, fall back to the bounding box
        public const long MinWasteAllowance = 4096;

        /// <summary>Clamp to the screen, drop empties, merge overlapping/adjacent/nearby rects, cap at
        /// MaxRects, and coalesce to a single full-screen rect when coverage exceeds 75%.
        /// Returns true when the result is the full screen.</summary>
        public static bool Normalize(RectList r, int width, int height)
        {
            int n = 0;
            for (int i = 0; i < r.Count; i++)
            {
                int x0 = Math.Max(0, r.X0[i]);
                int y0 = Math.Max(0, r.Y0[i]);
                int x1 = Math.Min(width, r.X1[i]);
                int y1 = Math.Min(height, r.Y1[i]);
                if (x1 <= x0 || y1 <= y0) continue;
                r.X0[n] = x0;
                r.Y0[n] = y0;
                r.X1[n] = x1;
                r.Y1[n] = y1;
                n++;
            }
            r.Count = n;
            if (n == 0) return false;

            if (n > MaxPreciseInput)
            {
                int bx0 = r.X0[0], by0 = r.Y0[0], bx1 = r.X1[0], by1 = r.Y1[0];
                for (int i = 1; i < n; i++)
                {
                    if (r.X0[i] < bx0) bx0 = r.X0[i];
                    if (r.Y0[i] < by0) by0 = r.Y0[i];
                    if (r.X1[i] > bx1) bx1 = r.X1[i];
                    if (r.Y1[i] > by1) by1 = r.Y1[i];
                }
                r.Count = 0;
                r.Add(bx0, by0, bx1, by1);
            }
            else
            {
                MergeCheap(r);
                while (r.Count > MaxRects)
                {
                    MergeBestPair(r);
                    MergeCheap(r);
                }
            }

            long total = 0;
            for (int i = 0; i < r.Count; i++) total += r.Area(i);
            long screen = (long)width * height;
            bool full = total * 4 > screen * 3 ||
                        (r.Count == 1 && r.X0[0] == 0 && r.Y0[0] == 0 && r.X1[0] == width && r.Y1[0] == height);
            if (full)
            {
                r.Count = 0;
                r.Add(0, 0, width, height);
            }
            return full;
        }

        // Extra (non-dirty) pixels that merging i and j into their bounding box would add.
        static long Waste(RectList r, int i, int j)
        {
            long bx = Math.Max(r.X1[i], r.X1[j]) - Math.Min(r.X0[i], r.X0[j]);
            long by = Math.Max(r.Y1[i], r.Y1[j]) - Math.Min(r.Y0[i], r.Y0[j]);
            long ix = Math.Min(r.X1[i], r.X1[j]) - Math.Max(r.X0[i], r.X0[j]);
            long iy = Math.Min(r.Y1[i], r.Y1[j]) - Math.Max(r.Y0[i], r.Y0[j]);
            long inter = (ix > 0 && iy > 0) ? ix * iy : 0;
            return bx * by - (r.Area(i) + r.Area(j) - inter);
        }

        static void MergeInto(RectList r, int i, int j)
        {
            r.X0[i] = Math.Min(r.X0[i], r.X0[j]);
            r.Y0[i] = Math.Min(r.Y0[i], r.Y0[j]);
            r.X1[i] = Math.Max(r.X1[i], r.X1[j]);
            r.Y1[i] = Math.Max(r.Y1[i], r.Y1[j]);
            r.RemoveAtSwap(j);
        }

        // Merge every pair whose union wastes little (covers contained, overlapping, adjacent and
        // nearby fragments) until a fixed point is reached.
        static void MergeCheap(RectList r)
        {
            bool changed = true;
            while (changed)
            {
                changed = false;
                for (int i = 0; i < r.Count; i++)
                {
                    int j = i + 1;
                    while (j < r.Count)
                    {
                        long allowance = Math.Max(MinWasteAllowance, (r.Area(i) + r.Area(j)) / 4);
                        if (Waste(r, i, j) <= allowance)
                        {
                            MergeInto(r, i, j);
                            changed = true;
                        }
                        else
                        {
                            j++;
                        }
                    }
                }
            }
        }

        static void MergeBestPair(RectList r)
        {
            int bi = 0, bj = 1;
            long best = long.MaxValue;
            for (int i = 0; i < r.Count; i++)
            {
                for (int j = i + 1; j < r.Count; j++)
                {
                    long w = Waste(r, i, j);
                    if (w < best)
                    {
                        best = w;
                        bi = i;
                        bj = j;
                    }
                }
            }
            MergeInto(r, bi, bj);
        }
    }

    // =============================================================================================
    // Captured frame (reused; TCP pixels live in unmanaged memory, SQSH needs only tile metadata)
    // =============================================================================================
    internal sealed unsafe class CapturedFrame : IDisposable
    {
        /// <summary>Large rects are split into horizontal bands of at most this many bytes so that
        /// keyframes compress in parallel and no single tile is huge.</summary>
        public const long MaxTileBytes = 1L << 20;

        public int Width, Height;
        public bool Full;
        public long DirtyPixels;
        public int TileCount;
        public int[] TX = new int[128], TY = new int[128], TW = new int[128], TH = new int[128];
        public long[] TOff = new long[128];
        public IntPtr Pixels;
        public long PixelCap;
        public long PixelBytes;

        public void BuildTiles(RectList rects, int width, int height, bool full)
        {
            BuildTiles(rects, width, height, full, true);
        }

        public void BuildTilesForPublish(RectList rects, int width, int height, bool full)
        {
            BuildTiles(rects, width, height, full, false);
        }

        void BuildTiles(RectList rects, int width, int height, bool full, bool allocatePixels)
        {
            Width = width;
            Height = height;
            Full = full;
            TileCount = 0;
            DirtyPixels = 0;
            long off = 0;
            for (int i = 0; i < rects.Count; i++)
            {
                int x0 = rects.X0[i], y0 = rects.Y0[i];
                int w = rects.X1[i] - x0, h = rects.Y1[i] - y0;
                DirtyPixels += (long)w * h;
                long rowBytes = (long)w * 4;
                int rowsPer = (int)Math.Max(1, Math.Min(h, MaxTileBytes / rowBytes));
                for (int y = y0; y < y0 + h; y += rowsPer)
                {
                    int th = Math.Min(rowsPer, y0 + h - y);
                    AddTile(x0, y, w, th, off);
                    off += rowBytes * th;
                }
            }
            PixelBytes = off;
            if (allocatePixels) EnsurePixels(off);
        }

        void AddTile(int x, int y, int w, int h, long off)
        {
            if (TileCount == TX.Length)
            {
                int n = TX.Length * 2;
                Array.Resize(ref TX, n);
                Array.Resize(ref TY, n);
                Array.Resize(ref TW, n);
                Array.Resize(ref TH, n);
                Array.Resize(ref TOff, n);
            }
            TX[TileCount] = x;
            TY[TileCount] = y;
            TW[TileCount] = w;
            TH[TileCount] = h;
            TOff[TileCount] = off;
            TileCount++;
        }

        public void EnsurePixels(long bytes)
        {
            if (bytes <= PixelCap) return;
            if (Pixels != IntPtr.Zero) Marshal.FreeHGlobal(Pixels);
            long cap = Math.Max(bytes, 1L << 20);
            Pixels = Marshal.AllocHGlobal(new IntPtr(cap));
            PixelCap = cap;
        }

        /// <summary>Copy every tile out of a mapped BGRA surface into the tightly packed tile buffer.</summary>
        public void PackFrom(byte* surface, int pitch)
        {
            byte* dst = (byte*)Pixels;
            for (int t = 0; t < TileCount; t++)
            {
                int rowBytes = TW[t] * 4;
                byte* s = surface + (long)TY[t] * pitch + (long)TX[t] * 4;
                byte* d = dst + TOff[t];
                if (rowBytes == pitch)
                {
                    long bytes = (long)rowBytes * TH[t];
                    Buffer.MemoryCopy(s, d, bytes, bytes);
                }
                else
                {
                    for (int y = 0; y < TH[t]; y++)
                    {
                        Buffer.MemoryCopy(s, d, rowBytes, rowBytes);
                        s += pitch;
                        d += rowBytes;
                    }
                }
            }
        }

        public void Dispose()
        {
            if (Pixels != IntPtr.Zero)
            {
                Marshal.FreeHGlobal(Pixels);
                Pixels = IntPtr.Zero;
                PixelCap = 0;
            }
        }
    }

    // =============================================================================================
    // SQSH v1/v2 shared-memory frame publisher (must match src/fastframe.rs byte-for-byte)
    // =============================================================================================
    internal struct SqshLayout
    {
        public uint Stride;
        public uint Slot0Offset;
        public uint Slot1Offset;
        public uint Slot2Offset;
        public uint SlotSize;
        public long RequiredBytes;
        public long RequiredBytesV2;

        public bool FitsV2(long capacity)
        {
            return RequiredBytesV2 > 0 &&
                   RequiredBytesV2 <= capacity &&
                   Slot2Offset >= SqshPublisher.HeaderLength &&
                   (ulong)Slot2Offset + (ulong)SlotSize <= (ulong)int.MaxValue;
        }
    }

    internal sealed unsafe class SqshPublisher : IDisposable
    {
        public const uint Magic = 0x48535153;
        public const uint Version = 1;
        public const uint VersionV2 = 2;
        public const uint PixmanX8R8G8B8 = 0x20020888;
        public const int HeaderLength = 4096;
        public const int HeaderFieldsLength = 64;
        public const int HeaderV2FieldsLength = 128;
        public const int SeqOffset = 8;

        // SQSH v2 header extension offsets (must match src/fastframe.rs:1476-1484 byte-for-byte)
        public const int Slot2OffsetField = 64;
        public const int GenerationOffset = 68;
        public const int PubTsLoOffset = 72;
        public const int PubTsHiOffset = 76;
        public const int SlotState0Offset = 80;
        public const int SlotState1Offset = 84;
        public const int SlotState2Offset = 88;
        public const int ReleaseCountOffset = 92;
        public const int HostCapsOffset = 96;

        public const uint SlotFree = 0;
        public const uint SlotWriting = 1;
        public const uint SlotReady = 2;
        public const uint SlotInUse = 3;
        public const uint HostCapV2 = 1;

        readonly long capacity;
        readonly uint consoleIdx;
        byte* memory;
        SqshLayout layout;
        int currentWidth, currentHeight;
        bool geometryReady;
        bool usingV2;
        bool modeLogged;
        uint activeSlot;
        uint nextSlotHint;
        uint generation;
        uint sequence;
        long staleInUseStartTicks;

        public long LastCopyTicks;
        public long LastCopiedBytes;
        public long DroppedReadySlots;
        public long SlotBusySkips;
        public long StaleInUseResets;

        public bool UsingV2
        {
            get { return usingV2; }
        }

        public uint Generation
        {
            get { return generation; }
        }

        public SqshPublisher(byte* memory, long capacity, uint consoleIdx)
        {
            if (memory == null) throw new ArgumentNullException("memory");
            if (capacity < HeaderLength) throw new InvalidOperationException("SQSH mapping is smaller than its header page");
            this.memory = memory;
            this.capacity = capacity;
            this.consoleIdx = consoleIdx;
            // Clear guest-owned header bytes while preserving host-owned release_count (92..96)
            // and host_caps (96..100) which the sidecar writes when mapping ivshmem.
            for (int i = 0; i < ReleaseCountOffset; i++) memory[i] = 0;
            for (int i = HostCapsOffset + 4; i < HeaderLength; i++) memory[i] = 0;
            Thread.MemoryBarrier();
        }

        public uint ReadHostCaps()
        {
            if (memory == null) return 0;
            return (uint)Interlocked.CompareExchange(ref *((int*)(memory + HostCapsOffset)), 0, 0);
        }

        public bool WillUseV2(int width, int height)
        {
            if (memory == null) return false;
            if ((ReadHostCaps() & HostCapV2) == 0) return false;
            if (geometryReady && width == currentWidth && height == currentHeight)
                return layout.FitsV2(capacity);
            if (width <= 0 || height <= 0 || width > Sqff.MaxDim || height > Sqff.MaxDim)
                return false;
            return GetLayout(width, height).FitsV2(capacity);
        }

        public static SqshLayout GetLayout(int width, int height)
        {
            if (width <= 0 || height <= 0 || width > Sqff.MaxDim || height > Sqff.MaxDim)
                throw new InvalidOperationException("SQSH dimensions must be in 1.." + Sqff.MaxDim);
            ulong stride = (ulong)width * 4UL;
            ulong raw = stride * (ulong)height;
            ulong slot = (raw + HeaderLength - 1UL) & ~((ulong)HeaderLength - 1UL);
            ulong slot1 = (ulong)HeaderLength + slot;
            ulong required = slot1 + slot;
            if (required > uint.MaxValue) throw new InvalidOperationException("SQSH frame geometry exceeds 32-bit offsets");
            ulong slot2 = required;
            ulong requiredV2 = slot2 + slot;
            SqshLayout result = new SqshLayout();
            result.Stride = (uint)stride;
            result.Slot0Offset = HeaderLength;
            result.Slot1Offset = (uint)slot1;
            result.Slot2Offset = slot2 <= uint.MaxValue ? (uint)slot2 : 0u;
            result.SlotSize = (uint)slot;
            result.RequiredBytes = (long)required;
            result.RequiredBytesV2 = requiredV2 <= (ulong)long.MaxValue ? (long)requiredV2 : long.MaxValue;
            return result;
        }

        int* SlotStatePtr(uint slot)
        {
            return (int*)(memory + SlotState0Offset + (int)(slot * 4u));
        }

        void ResetV2SlotStates()
        {
            Thread.MemoryBarrier();
            for (uint s = 0; s < 3; s++)
                Interlocked.Exchange(ref *SlotStatePtr(s), (int)SlotFree);
        }

        void BumpGenerationAndResetSlots()
        {
            generation = unchecked(generation + 1);
            if (generation == 0) generation = 1;
            Thread.MemoryBarrier();
            Interlocked.Exchange(ref *((int*)(memory + GenerationOffset)), (int)generation);
            ResetV2SlotStates();
            nextSlotHint = 0;
            staleInUseStartTicks = 0;
        }

        bool TryAcquireV2SlotOnce(out uint acquiredSlot)
        {
            uint start = nextSlotHint % 3u;
            // Pass 1: prefer a FREE slot so we never overwrite an unread frame.
            for (uint k = 0; k < 3; k++)
            {
                uint s = (start + k) % 3u;
                if ((uint)Interlocked.CompareExchange(ref *SlotStatePtr(s), (int)SlotWriting, (int)SlotFree) == SlotFree)
                {
                    nextSlotHint = (s + 1u) % 3u;
                    acquiredSlot = s;
                    return true;
                }
            }
            // Pass 2: if all slots are occupied and host lagged, recycle an unconsumed READY slot
            // without ever touching a host-leased IN_USE slot.
            for (uint k = 0; k < 3; k++)
            {
                uint s = (start + k) % 3u;
                if ((uint)Interlocked.CompareExchange(ref *SlotStatePtr(s), (int)SlotWriting, (int)SlotReady) == SlotReady)
                {
                    DroppedReadySlots++;
                    nextSlotHint = (s + 1u) % 3u;
                    acquiredSlot = s;
                    return true;
                }
            }
            acquiredSlot = 0;
            return false;
        }

        bool AcquireV2Slot(out uint acquiredSlot)
        {
            if (TryAcquireV2SlotOnce(out acquiredSlot))
            {
                staleInUseStartTicks = 0;
                return true;
            }
            // All 3 slots are currently IN_USE by the host; wait briefly for wl_buffer.release.
            long now = Stopwatch.GetTimestamp();
            long freq = Stopwatch.Frequency;
            long waitDeadline = now + freq * 4 / 1000;   // up to 4 ms bounded wait
            long spinDeadline = now + freq / 5000;       // first ~200 us spin, then yield
            while (Stopwatch.GetTimestamp() < waitDeadline)
            {
                if (Stopwatch.GetTimestamp() < spinDeadline)
                    Thread.SpinWait(64);
                else
                    Thread.Sleep(0);
                if (TryAcquireV2SlotOnce(out acquiredSlot))
                {
                    staleInUseStartTicks = 0;
                    return true;
                }
            }
            // Guard against a dead/restarted host leaving all 3 slots permanently IN_USE.
            long after = Stopwatch.GetTimestamp();
            if (staleInUseStartTicks == 0)
            {
                staleInUseStartTicks = after;
            }
            else if (after - staleInUseStartTicks >= freq / 4)   // > 250 ms continuously wedged
            {
                StaleInUseResets++;
                Log.Info("SQSH v2: all 3 slots stayed IN_USE >250 ms; bumping generation and resetting slots");
                BumpGenerationAndResetSlots();
                if (TryAcquireV2SlotOnce(out acquiredSlot)) return true;
            }
            SlotBusySkips++;
            acquiredSlot = 0;
            return false;
        }

        static ulong NowMonotonicNs()
        {
            ulong ticks = (ulong)Stopwatch.GetTimestamp();
            ulong freq = (ulong)Stopwatch.Frequency;
            ulong sec = ticks / freq;
            ulong rem = ticks % freq;
            return sec * 1000000000UL + (rem * 1000000000UL) / freq;
        }

        public bool Publish(CapturedFrame frame, byte* surface, int pitch)
        {
            if (memory == null) throw new ObjectDisposedException("SqshPublisher");
            if (surface == null) throw new ArgumentNullException("surface");
            bool geometryChange = !geometryReady || frame.Width != currentWidth || frame.Height != currentHeight;
            SqshLayout next = geometryChange ? GetLayout(frame.Width, frame.Height) : layout;
            if ((long)pitch < (long)next.Stride)
                throw new InvalidOperationException("DXGI row pitch is smaller than the SQSH stride");
            if (next.RequiredBytes > capacity)
                throw new InvalidOperationException("SQSH mapping is too small: need " + next.RequiredBytes +
                    " bytes for two " + frame.Width + "x" + frame.Height + " slots, have " + capacity);

            uint hostCaps = ReadHostCaps();
            bool wantV2 = (hostCaps & HostCapV2) != 0 && next.FitsV2(capacity);

            if (wantV2)
            {
                bool reinitV2 = !usingV2 || geometryChange;
                if (reinitV2)
                    BumpGenerationAndResetSlots();
                if (!modeLogged || !usingV2 || geometryChange)
                {
                    Log.Info("SQSH mode: v2 3-slot lease rotation ({0}x{1}, BAR {2:F1} MiB >= {3:F1} MiB, gen={4})",
                        frame.Width, frame.Height, capacity / 1048576.0, next.RequiredBytesV2 / 1048576.0, generation);
                    modeLogged = true;
                }

                uint slotIdx;
                if (!AcquireV2Slot(out slotIdx))
                {
                    LastCopyTicks = 0;
                    LastCopiedBytes = 0;
                    return false;
                }

                int dirtyX = 0, dirtyY = 0, dirtyW = frame.Width, dirtyH = frame.Height;
                if (!frame.Full && !reinitV2)
                {
                    if (frame.TileCount == 0)
                    {
                        Interlocked.Exchange(ref *SlotStatePtr(slotIdx), (int)SlotFree);
                        throw new InvalidOperationException("SQSH delta has no dirty rectangles");
                    }
                    int x0 = int.MaxValue, y0 = int.MaxValue, x1 = 0, y1 = 0;
                    for (int i = 0; i < frame.TileCount; i++)
                    {
                        int x = frame.TX[i], y = frame.TY[i], w = frame.TW[i], h = frame.TH[i];
                        if (x < 0 || y < 0 || w <= 0 || h <= 0 || x + w > frame.Width || y + h > frame.Height)
                        {
                            Interlocked.Exchange(ref *SlotStatePtr(slotIdx), (int)SlotFree);
                            throw new InvalidOperationException("SQSH dirty rectangle is outside the frame");
                        }
                        if (x < x0) x0 = x;
                        if (y < y0) y0 = y;
                        if (x + w > x1) x1 = x + w;
                        if (y + h > y1) y1 = y + h;
                    }
                    dirtyX = x0;
                    dirtyY = y0;
                    dirtyW = x1 - x0;
                    dirtyH = y1 - y0;
                }

                uint slotOff = slotIdx == 0 ? next.Slot0Offset : (slotIdx == 1 ? next.Slot1Offset : next.Slot2Offset);
                byte* slot = memory + slotOff;
                long t0 = Stopwatch.GetTimestamp();
                // SQSH v2 always writes a complete frame into the acquired slot so rotating slots
                // never expose stale pixels from earlier frames, while preserving dirty rect metadata.
                long copied = CopyRows(surface, pitch, slot, next.Stride, 0, 0, frame.Width, frame.Height);
                LastCopyTicks = Stopwatch.GetTimestamp() - t0;
                LastCopiedBytes = copied;

                activeSlot = slotIdx;
                layout = next;
                currentWidth = frame.Width;
                currentHeight = frame.Height;
                geometryReady = true;
                usingV2 = true;

                ulong pubTs = NowMonotonicNs();
                Sqff.PutU32(memory + 12, activeSlot);
                Sqff.PutU32(memory + 16, consoleIdx);
                Sqff.PutU32(memory + 20, (uint)frame.Width);
                Sqff.PutU32(memory + 24, (uint)frame.Height);
                Sqff.PutU32(memory + 28, next.Stride);
                Sqff.PutU32(memory + 32, PixmanX8R8G8B8);
                Sqff.PutU32(memory + 36, next.Slot0Offset);
                Sqff.PutU32(memory + 40, next.Slot1Offset);
                Sqff.PutU32(memory + 44, next.SlotSize);
                Sqff.PutU32(memory + 48, (uint)dirtyX);
                Sqff.PutU32(memory + 52, (uint)dirtyY);
                Sqff.PutU32(memory + 56, (uint)dirtyW);
                Sqff.PutU32(memory + 60, (uint)dirtyH);
                Sqff.PutU32(memory + Slot2OffsetField, next.Slot2Offset);
                Sqff.PutU32(memory + GenerationOffset, generation);
                Sqff.PutU32(memory + PubTsLoOffset, (uint)(pubTs & 0xFFFFFFFFUL));
                Sqff.PutU32(memory + PubTsHiOffset, (uint)(pubTs >> 32));
                Sqff.PutU32(memory + 4, VersionV2);
                Sqff.PutU32(memory, Magic);
                // Release-store READY(2) before Release-incrementing seq.
                Thread.MemoryBarrier();
                Interlocked.Exchange(ref *SlotStatePtr(slotIdx), (int)SlotReady);
                PublishSequence();
                return true;
            }

            // SQSH v1 fallback (2-slot; used when host does not advertise v2 or BAR2 < 3 slots)
            bool downgradedFromV2 = usingV2;
            if (downgradedFromV2)
            {
                BumpGenerationAndResetSlots();
                usingV2 = false;
            }
            if (!modeLogged || downgradedFromV2 || geometryChange)
            {
                Log.Info("SQSH mode: v1 2-slot fallback ({0}x{1}, host_caps=0x{2:X}, BAR {3:F1} MiB, v2 needs {4:F1} MiB)",
                    frame.Width, frame.Height, hostCaps, capacity / 1048576.0, next.RequiredBytesV2 / 1048576.0);
                modeLogged = true;
            }
            if (geometryChange || downgradedFromV2)
                activeSlot = (geometryReady && activeSlot == 0u) ? 1u : 0u;
            byte* v1Slot = memory + (activeSlot == 0 ? next.Slot0Offset : next.Slot1Offset);

            int v1DirtyX = 0, v1DirtyY = 0, v1DirtyW = frame.Width, v1DirtyH = frame.Height;
            long v1Copied = 0;
            long v1T0 = Stopwatch.GetTimestamp();
            if (frame.Full || geometryChange || downgradedFromV2)
            {
                v1Copied = CopyRows(surface, pitch, v1Slot, next.Stride, 0, 0, frame.Width, frame.Height);
            }
            else
            {
                if (frame.TileCount == 0) throw new InvalidOperationException("SQSH delta has no dirty rectangles");
                int x0 = int.MaxValue, y0 = int.MaxValue, x1 = 0, y1 = 0;
                for (int i = 0; i < frame.TileCount; i++)
                {
                    int x = frame.TX[i], y = frame.TY[i], w = frame.TW[i], h = frame.TH[i];
                    if (x < 0 || y < 0 || w <= 0 || h <= 0 || x + w > frame.Width || y + h > frame.Height)
                        throw new InvalidOperationException("SQSH dirty rectangle is outside the frame");
                    v1Copied += CopyRows(surface, pitch, v1Slot, next.Stride, x, y, w, h);
                    if (x < x0) x0 = x;
                    if (y < y0) y0 = y;
                    if (x + w > x1) x1 = x + w;
                    if (y + h > y1) y1 = y + h;
                }
                v1DirtyX = x0;
                v1DirtyY = y0;
                v1DirtyW = x1 - x0;
                v1DirtyH = y1 - y0;
            }
            LastCopyTicks = Stopwatch.GetTimestamp() - v1T0;
            LastCopiedBytes = v1Copied;

            layout = next;
            currentWidth = frame.Width;
            currentHeight = frame.Height;
            geometryReady = true;
            Sqff.PutU32(memory + 12, activeSlot);
            Sqff.PutU32(memory + 16, consoleIdx);
            Sqff.PutU32(memory + 20, (uint)frame.Width);
            Sqff.PutU32(memory + 24, (uint)frame.Height);
            Sqff.PutU32(memory + 28, next.Stride);
            Sqff.PutU32(memory + 32, PixmanX8R8G8B8);
            Sqff.PutU32(memory + 36, next.Slot0Offset);
            Sqff.PutU32(memory + 40, next.Slot1Offset);
            Sqff.PutU32(memory + 44, next.SlotSize);
            Sqff.PutU32(memory + 48, (uint)v1DirtyX);
            Sqff.PutU32(memory + 52, (uint)v1DirtyY);
            Sqff.PutU32(memory + 56, (uint)v1DirtyW);
            Sqff.PutU32(memory + 60, (uint)v1DirtyH);
            Sqff.PutU32(memory + 4, Version);
            Sqff.PutU32(memory, Magic);
            PublishSequence();
            return true;
        }

        public void Invalidate()
        {
            if (memory == null) return;
            Sqff.PutU32(memory, 0);
            if (usingV2)
                BumpGenerationAndResetSlots();
            geometryReady = false;
            PublishSequence();
        }

        public bool Keepalive()
        {
            if (memory == null) throw new ObjectDisposedException("SqshPublisher");
            if (!geometryReady) return false;
            if (memory[0] != 0x53 || memory[1] != 0x51 || memory[2] != 0x53 || memory[3] != 0x48)
                throw new InvalidOperationException("SQSH header magic was lost");
            // Keep active_slot and v2 slot_state[*] untouched; write 0x0 zero-damage rect
            // so host refreshes liveness without emitting a bogus commit that poisons follows_source.
            Sqff.PutU32(memory + 48, 0);
            Sqff.PutU32(memory + 52, 0);
            Sqff.PutU32(memory + 56, 0);
            Sqff.PutU32(memory + 60, 0);
            LastCopyTicks = 0;
            LastCopiedBytes = 0;
            PublishSequence();
            return true;
        }

        static long CopyRows(byte* surface, int pitch, byte* slot, uint stride, int x, int y, int w, int h)
        {
            int rowBytes = w * 4;
            byte* src = surface + (long)y * pitch + (long)x * 4;
            byte* dst = slot + (long)y * stride + (long)x * 4;
            long total = (long)rowBytes * h;
            if (pitch == rowBytes && stride == (uint)rowBytes)
            {
                Buffer.MemoryCopy(src, dst, total, total);
            }
            else
            {
                for (int row = 0; row < h; row++)
                {
                    Buffer.MemoryCopy(src, dst, rowBytes, rowBytes);
                    src += pitch;
                    dst += stride;
                }
            }
            return total;
        }

        void PublishSequence()
        {
            uint next = unchecked(sequence + 1);
            if (next == 0) next = 1;
            Thread.MemoryBarrier();
            Interlocked.Exchange(ref *((int*)(memory + SeqOffset)), (int)next);
            sequence = next;
        }

        public void Dispose()
        {
            if (memory == null) return;
            Sqff.PutU32(memory, 0);
            if (usingV2)
                BumpGenerationAndResetSlots();
            PublishSequence();
            memory = null;
        }
    }

    // =============================================================================================
    // Red Hat VirtIO ivshmem and memory-mapped-file backends
    // =============================================================================================
    internal sealed unsafe class SharedMemoryMapping : IDisposable
    {
        IntPtr handle;
        IntPtr fileMapping;
        IntPtr view;
        bool device;
        byte* memory;

        public long Size;
        public int PeerId = -1;
        public string Description;

        public byte* Base
        {
            get { return memory; }
        }

        public static SharedMemoryMapping Open(Options options)
        {
            return options.ShmFile == null ? OpenDevice() : OpenFile(options.ShmFile);
        }

        static SharedMemoryMapping OpenFile(string path)
        {
            SharedMemoryMapping result = new SharedMemoryMapping();
            result.Description = "memory-mapped file SQSH test hook";
            try
            {
                result.handle = Native.CreateFileW(path, Native.GENERIC_READ | Native.GENERIC_WRITE,
                    Native.FILE_SHARE_READ | Native.FILE_SHARE_WRITE, IntPtr.Zero, Native.OPEN_EXISTING,
                    Native.FILE_ATTRIBUTE_NORMAL, IntPtr.Zero);
                if (result.handle == Native.INVALID_HANDLE_VALUE)
                    throw Win32("open shared-memory file");
                long length;
                if (!Native.GetFileSizeEx(result.handle, out length))
                    throw Win32("query shared-memory file size");
                if (length < SqshPublisher.HeaderLength)
                    throw new InvalidOperationException("shared-memory file must be pre-sized to at least " +
                        SqshPublisher.HeaderLength + " bytes");
                result.fileMapping = Native.CreateFileMappingW(result.handle, IntPtr.Zero, Native.PAGE_READWRITE,
                    (uint)((ulong)length >> 32), (uint)length, null);
                if (result.fileMapping == IntPtr.Zero) throw Win32("CreateFileMappingW");
                result.view = Native.MapViewOfFile(result.fileMapping, Native.FILE_MAP_ALL_ACCESS, 0, 0,
                    new UIntPtr((ulong)length));
                if (result.view == IntPtr.Zero) throw Win32("MapViewOfFile");
                result.memory = (byte*)result.view;
                result.Size = length;
                return result;
            }
            catch
            {
                result.Dispose();
                throw;
            }
        }

        static SharedMemoryMapping OpenDevice()
        {
            SharedMemoryMapping result = new SharedMemoryMapping();
            result.Description = "Red Hat VirtIO ivshmem";
            result.device = true;
            try
            {
                result.handle = OpenDeviceHandle();
                ushort peer;
                uint returned;
                if (Native.DeviceIoControl(result.handle, Native.IOCTL_IVSHMEM_REQUEST_PEERID, null, 0,
                    &peer, (uint)sizeof(ushort), out returned, IntPtr.Zero) && returned == sizeof(ushort))
                    result.PeerId = peer;

                ulong driverSize;
                if (!Native.DeviceIoControl(result.handle, Native.IOCTL_IVSHMEM_REQUEST_SIZE, null, 0,
                    &driverSize, (uint)sizeof(ulong), out returned, IntPtr.Zero) || returned != sizeof(ulong))
                    throw Win32("IOCTL_IVSHMEM_REQUEST_SIZE");
                if (driverSize < SqshPublisher.HeaderLength || driverSize > long.MaxValue)
                    throw new InvalidOperationException("ivshmem returned an invalid shared-memory size");

                IVSHMEM_MMAP map;
                int error;
                if (!RequestMap(result.handle, Native.IVSHMEM_CACHE_WRITECOMBINED, 1, out map, out error) &&
                    !RequestMap(result.handle, Native.IVSHMEM_CACHE_NONCACHED, 1, out map, out error) &&
                    !RequestMap(result.handle, Native.IVSHMEM_CACHE_NONCACHED, 0, out map, out error))
                    throw new InvalidOperationException("IOCTL_IVSHMEM_REQUEST_MMAP failed (Win32 error " + error + ")");
                result.view = map.Pointer;
                result.memory = (byte*)map.Pointer;
                if (map.Size != driverSize)
                    throw new InvalidOperationException("ivshmem returned an inconsistent mapping");
                result.Size = (long)map.Size;
                return result;
            }
            catch
            {
                result.Dispose();
                throw;
            }
        }

        static bool RequestMap(IntPtr deviceHandle, byte cacheMode, uint inputSize, out IVSHMEM_MMAP map, out int error)
        {
            IVSHMEM_MMAP_CONFIG config = new IVSHMEM_MMAP_CONFIG();
            config.CacheMode = cacheMode;
            IVSHMEM_MMAP result = new IVSHMEM_MMAP();
            uint returned;
            bool ok = Native.DeviceIoControl(deviceHandle, Native.IOCTL_IVSHMEM_REQUEST_MMAP,
                &config, inputSize, &result, (uint)sizeof(IVSHMEM_MMAP), out returned, IntPtr.Zero);
            map = result;
            error = ok ? 0 : Marshal.GetLastWin32Error();
            if (ok && (returned != sizeof(IVSHMEM_MMAP) || map.Pointer == IntPtr.Zero || map.Size == 0))
            {
                if (map.Pointer != IntPtr.Zero)
                {
                    uint ignored;
                    Native.DeviceIoControl(deviceHandle, Native.IOCTL_IVSHMEM_RELEASE_MMAP, null, 0, null, 0,
                        out ignored, IntPtr.Zero);
                }
                error = Native.ERROR_INVALID_DATA;
                return false;
            }
            return ok;
        }

        public static bool TryGetDeviceSize(out ulong size, out string error)
        {
            size = 0;
            error = null;
            IntPtr deviceHandle = IntPtr.Zero;
            try
            {
                deviceHandle = OpenDeviceHandle();
                ulong driverSize;
                uint returned;
                if (!Native.DeviceIoControl(deviceHandle, Native.IOCTL_IVSHMEM_REQUEST_SIZE, null, 0,
                    &driverSize, (uint)sizeof(ulong), out returned, IntPtr.Zero) || returned != sizeof(ulong))
                    throw Win32("IOCTL_IVSHMEM_REQUEST_SIZE");
                size = driverSize;
                return true;
            }
            catch (Exception e)
            {
                size = 0;
                error = e.Message;
                return false;
            }
            finally
            {
                if (deviceHandle != IntPtr.Zero && deviceHandle != Native.INVALID_HANDLE_VALUE)
                    Native.CloseHandle(deviceHandle);
            }
        }

        static IntPtr OpenDeviceHandle()
        {
            Guid guid = Guids.GUID_DEVINTERFACE_IVSHMEM;
            IntPtr set = Native.SetupDiGetClassDevs(ref guid, IntPtr.Zero, IntPtr.Zero,
                Native.DIGCF_PRESENT | Native.DIGCF_DEVICEINTERFACE);
            if (set == Native.INVALID_HANDLE_VALUE) throw Win32("SetupDiGetClassDevs");
            try
            {
                int lastError = Native.ERROR_NO_MORE_ITEMS;
                for (uint index = 0; ; index++)
                {
                    SP_DEVICE_INTERFACE_DATA data = new SP_DEVICE_INTERFACE_DATA();
                    data.cbSize = (uint)sizeof(SP_DEVICE_INTERFACE_DATA);
                    if (!Native.SetupDiEnumDeviceInterfaces(set, IntPtr.Zero, ref guid, index, ref data))
                    {
                        lastError = Marshal.GetLastWin32Error();
                        break;
                    }
                    uint required;
                    Native.SetupDiGetDeviceInterfaceDetailW(set, ref data, IntPtr.Zero, 0, out required, IntPtr.Zero);
                    if (required < 6 || required > 1024 * 1024) continue;
                    IntPtr detail = Marshal.AllocHGlobal((int)required);
                    try
                    {
                        Marshal.WriteInt32(detail, 0, Native.SP_DEVICE_INTERFACE_DETAIL_DATA_W_CB_SIZE);
                        uint actual;
                        if (!Native.SetupDiGetDeviceInterfaceDetailW(set, ref data, detail, required,
                            out actual, IntPtr.Zero))
                        {
                            lastError = Marshal.GetLastWin32Error();
                            continue;
                        }
                        string path = Marshal.PtrToStringUni(IntPtr.Add(detail, 4));
                        IntPtr opened = Native.CreateFileW(path, Native.GENERIC_READ | Native.GENERIC_WRITE,
                            Native.FILE_SHARE_READ | Native.FILE_SHARE_WRITE, IntPtr.Zero, Native.OPEN_EXISTING,
                            Native.FILE_ATTRIBUTE_NORMAL, IntPtr.Zero);
                        if (opened != Native.INVALID_HANDLE_VALUE) return opened;
                        lastError = Marshal.GetLastWin32Error();
                    }
                    finally
                    {
                        Marshal.FreeHGlobal(detail);
                    }
                }
                throw new InvalidOperationException(lastError == Native.ERROR_NO_MORE_ITEMS
                    ? "no present Red Hat VirtIO ivshmem device interface was found"
                    : "open ivshmem device failed (Win32 error " + lastError + ")");
            }
            finally
            {
                Native.SetupDiDestroyDeviceInfoList(set);
            }
        }

        static InvalidOperationException Win32(string operation)
        {
            return new InvalidOperationException(operation + " failed (Win32 error " + Marshal.GetLastWin32Error() + ")");
        }

        public void Dispose()
        {
            if (view != IntPtr.Zero)
            {
                if (device)
                {
                    uint returned;
                    Native.DeviceIoControl(handle, Native.IOCTL_IVSHMEM_RELEASE_MMAP, null, 0, null, 0,
                        out returned, IntPtr.Zero);
                }
                else
                {
                    Native.UnmapViewOfFile(view);
                }
                view = IntPtr.Zero;
                memory = null;
            }
            if (fileMapping != IntPtr.Zero)
            {
                Native.CloseHandle(fileMapping);
                fileMapping = IntPtr.Zero;
            }
            if (handle != IntPtr.Zero && handle != Native.INVALID_HANDLE_VALUE)
            {
                Native.CloseHandle(handle);
            }
            handle = IntPtr.Zero;
            Size = 0;
        }
    }

    // =============================================================================================
    // SQFF frame message builder (LZ4 tiles / raw fallback), parallel LZ4 for large frames
    // =============================================================================================
    internal sealed unsafe class FrameEncoder : IDisposable
    {
        public const long ParallelThreshold = 1L << 20;

        readonly bool useLz4;
        readonly byte consoleIdx;
        readonly Lz4Encoder serial = new Lz4Encoder();
        readonly Stack<Lz4Encoder> pool = new Stack<Lz4Encoder>();
        readonly Func<Lz4Encoder> rentFn;
        readonly Func<int, ParallelLoopState, Lz4Encoder, Lz4Encoder> bodyFn;
        readonly Action<Lz4Encoder> returnFn;

        IntPtr comp;
        long compCap;
        long[] compOff = new long[128];
        int[] compLen = new int[128];

        byte[] send = new byte[0];
        GCHandle sendPin;
        byte* sendPtr;

        CapturedFrame current;

        // Results of the last Encode()
        public long LastEncodeTicks;
        public byte LastMsgType;
        public byte LastFlags;

        public FrameEncoder(bool useLz4, byte consoleIdx)
        {
            this.useLz4 = useLz4;
            this.consoleIdx = consoleIdx;
            rentFn = Rent;
            bodyFn = Body;
            returnFn = Return;
            EnsureSend(1 << 20);
        }

        public byte[] Buffer
        {
            get { return send; }
        }

        Lz4Encoder Rent()
        {
            lock (pool)
            {
                return pool.Count > 0 ? pool.Pop() : new Lz4Encoder();
            }
        }

        void Return(Lz4Encoder e)
        {
            lock (pool)
            {
                pool.Push(e);
            }
        }

        Lz4Encoder Body(int i, ParallelLoopState state, Lz4Encoder enc)
        {
            CompressTile(enc, i);
            return enc;
        }

        void CompressTile(Lz4Encoder enc, int i)
        {
            CapturedFrame f = current;
            int raw = f.TW[i] * f.TH[i] * 4;
            compLen[i] = enc.Compress((byte*)f.Pixels + f.TOff[i], raw, (byte*)comp + compOff[i],
                Lz4Encoder.MaxCompressedSize(raw));
        }

        void EnsureSend(long bytes)
        {
            if (bytes <= send.Length) return;
            if (bytes > int.MaxValue) throw new InvalidOperationException("frame too large");
            long cap = Math.Max(bytes, Math.Min(int.MaxValue, (long)send.Length * 3 / 2));
            if (sendPin.IsAllocated) sendPin.Free();
            send = new byte[cap];
            sendPin = GCHandle.Alloc(send, GCHandleType.Pinned);
            sendPtr = (byte*)sendPin.AddrOfPinnedObject();
        }

        void EnsureComp(CapturedFrame f)
        {
            if (compOff.Length < f.TileCount)
            {
                int n = Math.Max(f.TileCount, compOff.Length * 2);
                compOff = new long[n];
                compLen = new int[n];
            }
            long off = 0;
            for (int i = 0; i < f.TileCount; i++)
            {
                compOff[i] = off;
                off += Lz4Encoder.MaxCompressedSize(f.TW[i] * f.TH[i] * 4);
            }
            if (off > compCap)
            {
                if (comp != IntPtr.Zero) Marshal.FreeHGlobal(comp);
                long cap = Math.Max(off, 1L << 20);
                comp = Marshal.AllocHGlobal(new IntPtr(cap));
                compCap = cap;
            }
        }

        /// <summary>Builds one SQFF message for the frame into Buffer and returns its total length.</summary>
        public int Encode(CapturedFrame f, uint seq)
        {
            long t0 = Stopwatch.GetTimestamp();
            int tiles = f.TileCount;
            uint w = (uint)f.Width, h = (uint)f.Height, stride = (uint)f.Width * 4;
            byte flags = f.Full ? Sqff.FlagKeyframe : (byte)0;
            int length;

            if (useLz4)
            {
                EnsureComp(f);
                current = f;
                try
                {
                    if (tiles > 1 && f.PixelBytes >= ParallelThreshold && Environment.ProcessorCount > 1)
                        Parallel.For<Lz4Encoder>(0, tiles, rentFn, bodyFn, returnFn);
                    else
                        for (int i = 0; i < tiles; i++) CompressTile(serial, i);
                }
                finally
                {
                    current = null;
                }

                long totalComp = 0;
                for (int i = 0; i < tiles; i++) totalComp += compLen[i];
                if (totalComp < f.PixelBytes)
                {
                    long payload = (long)tiles * Sqff.TileHeaderSize + totalComp;
                    EnsureSend(Sqff.HeaderSize + payload);
                    Sqff.WriteHeader(sendPtr, Sqff.MsgFrameLz4Tiles, consoleIdx, flags, w, h, stride, seq,
                        (uint)payload, (uint)tiles);
                    byte* p = sendPtr + Sqff.HeaderSize;
                    for (int i = 0; i < tiles; i++)
                    {
                        WriteTileHeader(p, f, i, (uint)compLen[i]);
                        p += Sqff.TileHeaderSize;
                        System.Buffer.MemoryCopy((byte*)comp + compOff[i], p, compLen[i], compLen[i]);
                        p += compLen[i];
                    }
                    length = (int)(Sqff.HeaderSize + payload);
                    Finish(t0, Sqff.MsgFrameLz4Tiles, flags);
                    return length;
                }
                // LZ4 did not help: fall through to raw.
            }

            if (f.Full)
            {
                long payload = f.PixelBytes;   // == height * stride (bands are full-width and stacked)
                EnsureSend(Sqff.HeaderSize + payload);
                Sqff.WriteHeader(sendPtr, Sqff.MsgFrameRawBgra, consoleIdx, flags, w, h, stride, seq,
                    (uint)payload, 0);
                System.Buffer.MemoryCopy((byte*)f.Pixels, sendPtr + Sqff.HeaderSize, payload, payload);
                length = (int)(Sqff.HeaderSize + payload);
                Finish(t0, Sqff.MsgFrameRawBgra, flags);
                return length;
            }
            else
            {
                byte rflags = (byte)(flags | Sqff.FlagRawTiles);
                long payload = (long)tiles * Sqff.TileHeaderSize + f.PixelBytes;
                EnsureSend(Sqff.HeaderSize + payload);
                Sqff.WriteHeader(sendPtr, Sqff.MsgFrameLz4Tiles, consoleIdx, rflags, w, h, stride, seq,
                    (uint)payload, (uint)tiles);
                byte* p = sendPtr + Sqff.HeaderSize;
                for (int i = 0; i < tiles; i++)
                {
                    int raw = f.TW[i] * f.TH[i] * 4;
                    WriteTileHeader(p, f, i, (uint)raw);
                    p += Sqff.TileHeaderSize;
                    System.Buffer.MemoryCopy((byte*)f.Pixels + f.TOff[i], p, raw, raw);
                    p += raw;
                }
                length = (int)(Sqff.HeaderSize + payload);
                Finish(t0, Sqff.MsgFrameLz4Tiles, rflags);
                return length;
            }
        }

        static void WriteTileHeader(byte* p, CapturedFrame f, int i, uint compLength)
        {
            Sqff.PutU32(p, (uint)f.TX[i]);
            Sqff.PutU32(p + 4, (uint)f.TY[i]);
            Sqff.PutU32(p + 8, (uint)f.TW[i]);
            Sqff.PutU32(p + 12, (uint)f.TH[i]);
            Sqff.PutU32(p + 16, compLength);
        }

        void Finish(long t0, byte msgType, byte flags)
        {
            LastEncodeTicks = Stopwatch.GetTimestamp() - t0;
            LastMsgType = msgType;
            LastFlags = flags;
        }

        public void Dispose()
        {
            if (sendPin.IsAllocated) sendPin.Free();
            sendPtr = null;
            if (comp != IntPtr.Zero)
            {
                Marshal.FreeHGlobal(comp);
                comp = IntPtr.Zero;
                compCap = 0;
            }
        }
    }

    // =============================================================================================
    // Win32 / DXGI / D3D11 interop: structs (x64 layouts, explicit offsets), P/Invoke, constants
    // =============================================================================================

    // ivshmem/Public.h: UINT16 peerID @0, UINT64 size @8, PVOID ptr @16, UINT16 vectors @24.
    [StructLayout(LayoutKind.Explicit, Size = 32)]
    internal struct IVSHMEM_MMAP
    {
        [FieldOffset(0)] public ushort PeerId;
        [FieldOffset(8)] public ulong Size;
        [FieldOffset(16)] public IntPtr Pointer;
        [FieldOffset(24)] public ushort Vectors;
    }

    [StructLayout(LayoutKind.Explicit, Size = 1)]
    internal struct IVSHMEM_MMAP_CONFIG
    {
        [FieldOffset(0)] public byte CacheMode;
    }

    // setupapi.h x64: cbSize @0, GUID @4, flags @20, ULONG_PTR reserved @24.
    [StructLayout(LayoutKind.Explicit, Size = 32)]
    internal struct SP_DEVICE_INTERFACE_DATA
    {
        [FieldOffset(0)] public uint cbSize;
        [FieldOffset(4)] public Guid InterfaceClassGuid;
        [FieldOffset(20)] public uint Flags;
        [FieldOffset(24)] public UIntPtr Reserved;
    }

    // RECT (windef.h): 4 x LONG = 16 bytes
    [StructLayout(LayoutKind.Explicit, Size = 16)]
    internal struct RECT
    {
        [FieldOffset(0)] public int Left;
        [FieldOffset(4)] public int Top;
        [FieldOffset(8)] public int Right;
        [FieldOffset(12)] public int Bottom;
    }

    // DXGI_OUTDUPL_MOVE_RECT (dxgi1_2.h): POINT SourcePoint (8) + RECT DestinationRect (16) = 24 bytes
    [StructLayout(LayoutKind.Explicit, Size = 24)]
    internal struct DXGI_OUTDUPL_MOVE_RECT
    {
        [FieldOffset(0)] public int SourceX;
        [FieldOffset(4)] public int SourceY;
        [FieldOffset(8)] public int DestLeft;
        [FieldOffset(12)] public int DestTop;
        [FieldOffset(16)] public int DestRight;
        [FieldOffset(20)] public int DestBottom;
    }

    // DXGI_OUTDUPL_FRAME_INFO (dxgi1_2.h), x64 = 48 bytes:
    //   LARGE_INTEGER LastPresentTime @0, LARGE_INTEGER LastMouseUpdateTime @8, UINT AccumulatedFrames @16,
    //   BOOL RectsCoalesced @20, BOOL ProtectedContentMaskedOut @24,
    //   DXGI_OUTDUPL_POINTER_POSITION { POINT Position @28; BOOL Visible @36 },
    //   UINT TotalMetadataBufferSize @40, UINT PointerShapeBufferSize @44  (struct align 8 -> 48)
    [StructLayout(LayoutKind.Explicit, Size = 48)]
    internal struct DXGI_OUTDUPL_FRAME_INFO
    {
        [FieldOffset(0)] public long LastPresentTime;
        [FieldOffset(8)] public long LastMouseUpdateTime;
        [FieldOffset(16)] public uint AccumulatedFrames;
        [FieldOffset(20)] public int RectsCoalesced;
        [FieldOffset(24)] public int ProtectedContentMaskedOut;
        [FieldOffset(28)] public int PointerX;
        [FieldOffset(32)] public int PointerY;
        [FieldOffset(36)] public int PointerVisible;
        [FieldOffset(40)] public uint TotalMetadataBufferSize;
        [FieldOffset(44)] public uint PointerShapeBufferSize;
    }

    // DXGI_OUTDUPL_DESC (dxgi1_2.h) = 36 bytes:
    //   DXGI_MODE_DESC ModeDesc { Width @0, Height @4, RefreshRate{Num @8, Den @12}, Format @16,
    //                             ScanlineOrdering @20, Scaling @24 } (28), Rotation @28,
    //   BOOL DesktopImageInSystemMemory @32
    [StructLayout(LayoutKind.Explicit, Size = 36)]
    internal struct DXGI_OUTDUPL_DESC
    {
        [FieldOffset(0)] public uint Width;
        [FieldOffset(4)] public uint Height;
        [FieldOffset(8)] public uint RefreshNumerator;
        [FieldOffset(12)] public uint RefreshDenominator;
        [FieldOffset(16)] public uint Format;
        [FieldOffset(20)] public uint ScanlineOrdering;
        [FieldOffset(24)] public uint Scaling;
        [FieldOffset(28)] public uint Rotation;
        [FieldOffset(32)] public int DesktopImageInSystemMemory;
    }

    // DXGI_OUTPUT_DESC (dxgi.h), x64 = 96 bytes:
    //   WCHAR DeviceName[32] @0 (64), RECT DesktopCoordinates @64 (16), BOOL AttachedToDesktop @80,
    //   DXGI_MODE_ROTATION Rotation @84, HMONITOR Monitor @88 (8)
    [StructLayout(LayoutKind.Explicit, Size = 96)]
    internal unsafe struct DXGI_OUTPUT_DESC
    {
        [FieldOffset(0)] public fixed ushort DeviceName[32]; // ushort (not char): char makes the struct non-blittable for delegate marshaling
        [FieldOffset(64)] public int Left;
        [FieldOffset(68)] public int Top;
        [FieldOffset(72)] public int Right;
        [FieldOffset(76)] public int Bottom;
        [FieldOffset(80)] public int AttachedToDesktop;
        [FieldOffset(84)] public uint Rotation;
        [FieldOffset(88)] public IntPtr Monitor;
    }

    // DXGI_ADAPTER_DESC1 (dxgi.h), x64 = 312 bytes:
    //   WCHAR Description[128] @0 (256), UINT VendorId @256, DeviceId @260, SubSysId @264, Revision @268,
    //   SIZE_T DedicatedVideoMemory @272, DedicatedSystemMemory @280, SharedSystemMemory @288,
    //   LUID AdapterLuid @296 (8, align 4), UINT Flags @304 -> 308, padded to 312 (align 8)
    [StructLayout(LayoutKind.Explicit, Size = 312)]
    internal unsafe struct DXGI_ADAPTER_DESC1
    {
        [FieldOffset(0)] public fixed ushort Description[128];
        [FieldOffset(256)] public uint VendorId;
        [FieldOffset(260)] public uint DeviceId;
        [FieldOffset(264)] public uint SubSysId;
        [FieldOffset(268)] public uint Revision;
        [FieldOffset(272)] public UIntPtr DedicatedVideoMemory;
        [FieldOffset(280)] public UIntPtr DedicatedSystemMemory;
        [FieldOffset(288)] public UIntPtr SharedSystemMemory;
        [FieldOffset(296)] public uint AdapterLuidLow;
        [FieldOffset(300)] public int AdapterLuidHigh;
        [FieldOffset(304)] public uint Flags;
    }

    // D3D11_TEXTURE2D_DESC (d3d11.h) = 11 x UINT = 44 bytes
    [StructLayout(LayoutKind.Explicit, Size = 44)]
    internal struct D3D11_TEXTURE2D_DESC
    {
        [FieldOffset(0)] public uint Width;
        [FieldOffset(4)] public uint Height;
        [FieldOffset(8)] public uint MipLevels;
        [FieldOffset(12)] public uint ArraySize;
        [FieldOffset(16)] public uint Format;
        [FieldOffset(20)] public uint SampleCount;
        [FieldOffset(24)] public uint SampleQuality;
        [FieldOffset(28)] public uint Usage;
        [FieldOffset(32)] public uint BindFlags;
        [FieldOffset(36)] public uint CPUAccessFlags;
        [FieldOffset(40)] public uint MiscFlags;
    }

    // D3D11_MAPPED_SUBRESOURCE (d3d11.h), x64 = 16 bytes: void* pData @0, UINT RowPitch @8, UINT DepthPitch @12
    [StructLayout(LayoutKind.Explicit, Size = 16)]
    internal struct D3D11_MAPPED_SUBRESOURCE
    {
        [FieldOffset(0)] public IntPtr pData;
        [FieldOffset(8)] public uint RowPitch;
        [FieldOffset(12)] public uint DepthPitch;
    }

    // D3D11_BOX (d3d11.h) = 6 x UINT = 24 bytes: left, top, front, right, bottom, back
    [StructLayout(LayoutKind.Explicit, Size = 24)]
    internal struct D3D11_BOX
    {
        [FieldOffset(0)] public uint Left;
        [FieldOffset(4)] public uint Top;
        [FieldOffset(8)] public uint Front;
        [FieldOffset(12)] public uint Right;
        [FieldOffset(16)] public uint Bottom;
        [FieldOffset(20)] public uint Back;
    }

    // DEVMODEW (wingdi.h) = 220 bytes (display variant of the unions):
    //   WCHAR dmDeviceName[32] @0, WORD dmSpecVersion @64, dmDriverVersion @66, dmSize @68,
    //   dmDriverExtra @70, DWORD dmFields @72, POINTL dmPosition @76, DWORD dmDisplayOrientation @84,
    //   DWORD dmDisplayFixedOutput @88, short dmColor @92, dmDuplex @94, dmYResolution @96,
    //   dmTTOption @98, dmCollate @100, WCHAR dmFormName[32] @102, WORD dmLogPixels @166,
    //   DWORD dmBitsPerPel @168, dmPelsWidth @172, dmPelsHeight @176, dmDisplayFlags @180,
    //   dmDisplayFrequency @184, dmICMMethod @188, dmICMIntent @192, dmMediaType @196,
    //   dmDitherType @200, dmReserved1 @204, dmReserved2 @208, dmPanningWidth @212, dmPanningHeight @216
    [StructLayout(LayoutKind.Explicit, Size = 220)]
    internal unsafe struct DEVMODEW
    {
        [FieldOffset(0)] public fixed ushort dmDeviceName[32];
        [FieldOffset(64)] public ushort dmSpecVersion;
        [FieldOffset(66)] public ushort dmDriverVersion;
        [FieldOffset(68)] public ushort dmSize;
        [FieldOffset(70)] public ushort dmDriverExtra;
        [FieldOffset(72)] public uint dmFields;
        [FieldOffset(76)] public int dmPositionX;
        [FieldOffset(80)] public int dmPositionY;
        [FieldOffset(84)] public uint dmDisplayOrientation;
        [FieldOffset(88)] public uint dmDisplayFixedOutput;
        [FieldOffset(92)] public short dmColor;
        [FieldOffset(94)] public short dmDuplex;
        [FieldOffset(96)] public short dmYResolution;
        [FieldOffset(98)] public short dmTTOption;
        [FieldOffset(100)] public short dmCollate;
        [FieldOffset(102)] public fixed ushort dmFormName[32];
        [FieldOffset(166)] public ushort dmLogPixels;
        [FieldOffset(168)] public uint dmBitsPerPel;
        [FieldOffset(172)] public uint dmPelsWidth;
        [FieldOffset(176)] public uint dmPelsHeight;
        [FieldOffset(180)] public uint dmDisplayFlags;
        [FieldOffset(184)] public uint dmDisplayFrequency;
        [FieldOffset(188)] public uint dmICMMethod;
        [FieldOffset(192)] public uint dmICMIntent;
        [FieldOffset(196)] public uint dmMediaType;
        [FieldOffset(200)] public uint dmDitherType;
        [FieldOffset(204)] public uint dmReserved1;
        [FieldOffset(208)] public uint dmReserved2;
        [FieldOffset(212)] public uint dmPanningWidth;
        [FieldOffset(216)] public uint dmPanningHeight;
    }

    // DISPLAY_DEVICEW (wingdi.h) = 840 bytes:
    //   DWORD cb @0, WCHAR DeviceName[32] @4, WCHAR DeviceString[128] @68, DWORD StateFlags @324,
    //   WCHAR DeviceID[128] @328, WCHAR DeviceKey[128] @584
    [StructLayout(LayoutKind.Explicit, Size = 840)]
    internal unsafe struct DISPLAY_DEVICEW
    {
        [FieldOffset(0)] public uint cb;
        [FieldOffset(4)] public fixed ushort DeviceName[32];
        [FieldOffset(68)] public fixed ushort DeviceString[128];
        [FieldOffset(324)] public uint StateFlags;
        [FieldOffset(328)] public fixed ushort DeviceID[128];
        [FieldOffset(584)] public fixed ushort DeviceKey[128];
    }

    internal static class HResults
    {
        public const int S_OK = 0;
        public const int E_FAIL = unchecked((int)0x80004005);
        public const int E_ACCESSDENIED = unchecked((int)0x80070005);
        public const int DXGI_ERROR_INVALID_CALL = unchecked((int)0x887A0001);
        public const int DXGI_ERROR_NOT_FOUND = unchecked((int)0x887A0002);
        public const int DXGI_ERROR_MORE_DATA = unchecked((int)0x887A0003);
        public const int DXGI_ERROR_UNSUPPORTED = unchecked((int)0x887A0004);
        public const int DXGI_ERROR_DEVICE_REMOVED = unchecked((int)0x887A0005);
        public const int DXGI_ERROR_DEVICE_RESET = unchecked((int)0x887A0007);
        public const int DXGI_ERROR_NOT_CURRENTLY_AVAILABLE = unchecked((int)0x887A0022);
        public const int DXGI_ERROR_ACCESS_LOST = unchecked((int)0x887A0026);
        public const int DXGI_ERROR_WAIT_TIMEOUT = unchecked((int)0x887A0027);
        public const int DXGI_ERROR_SESSION_DISCONNECTED = unchecked((int)0x887A0028);

        public static string Name(int hr)
        {
            switch (hr)
            {
                case S_OK: return "S_OK";
                case E_FAIL: return "E_FAIL";
                case E_ACCESSDENIED: return "E_ACCESSDENIED (secure desktop / UAC / lock screen?)";
                case DXGI_ERROR_INVALID_CALL: return "DXGI_ERROR_INVALID_CALL";
                case DXGI_ERROR_NOT_FOUND: return "DXGI_ERROR_NOT_FOUND";
                case DXGI_ERROR_MORE_DATA: return "DXGI_ERROR_MORE_DATA";
                case DXGI_ERROR_UNSUPPORTED: return "DXGI_ERROR_UNSUPPORTED";
                case DXGI_ERROR_DEVICE_REMOVED: return "DXGI_ERROR_DEVICE_REMOVED";
                case DXGI_ERROR_DEVICE_RESET: return "DXGI_ERROR_DEVICE_RESET";
                case DXGI_ERROR_NOT_CURRENTLY_AVAILABLE: return "DXGI_ERROR_NOT_CURRENTLY_AVAILABLE (too many duplications?)";
                case DXGI_ERROR_ACCESS_LOST: return "DXGI_ERROR_ACCESS_LOST";
                case DXGI_ERROR_WAIT_TIMEOUT: return "DXGI_ERROR_WAIT_TIMEOUT";
                case DXGI_ERROR_SESSION_DISCONNECTED: return "DXGI_ERROR_SESSION_DISCONNECTED";
                default: return Log.Hr(hr);
            }
        }
    }

    internal static class Guids
    {
        // dxgi.h:    IDXGIFactory1   {770aae78-f26f-4dba-a829-253c83d1b387}
        public static readonly Guid IDXGIFactory1 = new Guid("770aae78-f26f-4dba-a829-253c83d1b387");
        // dxgi1_2.h: IDXGIOutput1    {00cddea8-939b-4b83-a340-a685226666cc}
        public static readonly Guid IDXGIOutput1 = new Guid("00cddea8-939b-4b83-a340-a685226666cc");
        // d3d11.h:   ID3D11Texture2D {6f15aaf2-d208-4e89-9ab4-489535d34f9c}
        public static readonly Guid ID3D11Texture2D = new Guid("6f15aaf2-d208-4e89-9ab4-489535d34f9c");
        public static readonly Guid GUID_DEVINTERFACE_IVSHMEM = new Guid("df576976-569d-4672-95a0-f57e4ea0b210");
    }

    // ---------------------------------------------------------------------------------------------
    // COM vtable slot indices (x64; pointer-sized slots, declaration order in the SDK headers)
    // ---------------------------------------------------------------------------------------------
    internal static class Slots
    {
        // IUnknown: QueryInterface 0, AddRef 1, Release 2
        public const int IUnknown_QueryInterface = 0;
        public const int IUnknown_AddRef = 1;
        public const int IUnknown_Release = 2;

        // IDXGIObject : IUnknown          SetPrivateData 3, SetPrivateDataInterface 4, GetPrivateData 5, GetParent 6
        // IDXGIFactory : IDXGIObject      EnumAdapters 7, MakeWindowAssociation 8, GetWindowAssociation 9,
        //                                 CreateSwapChain 10, CreateSoftwareAdapter 11
        // IDXGIFactory1 : IDXGIFactory    EnumAdapters1 12, IsCurrent 13
        public const int IDXGIFactory1_EnumAdapters1 = 12;

        // IDXGIAdapter : IDXGIObject      EnumOutputs 7, GetDesc 8, CheckInterfaceSupport 9
        // IDXGIAdapter1 : IDXGIAdapter    GetDesc1 10
        public const int IDXGIAdapter_EnumOutputs = 7;
        public const int IDXGIAdapter1_GetDesc1 = 10;

        // IDXGIOutput : IDXGIObject       GetDesc 7, GetDisplayModeList 8, FindClosestMatchingMode 9,
        //                                 WaitForVBlank 10, TakeOwnership 11, ReleaseOwnership 12,
        //                                 GetGammaControlCapabilities 13, SetGammaControl 14, GetGammaControl 15,
        //                                 SetDisplaySurface 16, GetDisplaySurfaceData 17, GetFrameStatistics 18
        // IDXGIOutput1 : IDXGIOutput      GetDisplayModeList1 19, FindClosestMatchingMode1 20,
        //                                 GetDisplaySurfaceData1 21, DuplicateOutput 22
        public const int IDXGIOutput_GetDesc = 7;
        public const int IDXGIOutput1_DuplicateOutput = 22;

        // IDXGIOutputDuplication : IDXGIObject
        //   GetDesc 7, AcquireNextFrame 8, GetFrameDirtyRects 9, GetFrameMoveRects 10,
        //   GetFramePointerShape 11, MapDesktopSurface 12, UnMapDesktopSurface 13, ReleaseFrame 14
        public const int IDXGIOutputDuplication_GetDesc = 7;
        public const int IDXGIOutputDuplication_AcquireNextFrame = 8;
        public const int IDXGIOutputDuplication_GetFrameDirtyRects = 9;
        public const int IDXGIOutputDuplication_GetFrameMoveRects = 10;
        public const int IDXGIOutputDuplication_GetFramePointerShape = 11;
        public const int IDXGIOutputDuplication_MapDesktopSurface = 12;
        public const int IDXGIOutputDuplication_UnMapDesktopSurface = 13;
        public const int IDXGIOutputDuplication_ReleaseFrame = 14;

        // ID3D11Device : IUnknown         CreateBuffer 3, CreateTexture1D 4, CreateTexture2D 5, ...
        public const int ID3D11Device_CreateTexture2D = 5;

        // ID3D11DeviceChild : IUnknown    GetDevice 3, GetPrivateData 4, SetPrivateData 5, SetPrivateDataInterface 6
        // ID3D11DeviceContext : ID3D11DeviceChild
        //   VSSetConstantBuffers 7, PSSetShaderResources 8, PSSetShader 9, PSSetSamplers 10, VSSetShader 11,
        //   DrawIndexed 12, Draw 13, Map 14, Unmap 15, PSSetConstantBuffers 16, IASetInputLayout 17,
        //   IASetVertexBuffers 18, IASetIndexBuffer 19, DrawIndexedInstanced 20, DrawInstanced 21,
        //   GSSetConstantBuffers 22, GSSetShader 23, IASetPrimitiveTopology 24, VSSetShaderResources 25,
        //   VSSetSamplers 26, Begin 27, End 28, GetData 29, SetPredication 30, GSSetShaderResources 31,
        //   GSSetSamplers 32, OMSetRenderTargets 33, OMSetRenderTargetsAndUnorderedAccessViews 34,
        //   OMSetBlendState 35, OMSetDepthStencilState 36, SOSetTargets 37, DrawAuto 38,
        //   DrawIndexedInstancedIndirect 39, DrawInstancedIndirect 40, Dispatch 41, DispatchIndirect 42,
        //   RSSetState 43, RSSetViewports 44, RSSetScissorRects 45, CopySubresourceRegion 46, CopyResource 47
        public const int ID3D11DeviceContext_Map = 14;
        public const int ID3D11DeviceContext_Unmap = 15;
        public const int ID3D11DeviceContext_CopySubresourceRegion = 46;
        public const int ID3D11DeviceContext_CopyResource = 47;

        // ID3D11Resource : ID3D11DeviceChild   GetType 7, SetEvictionPriority 8, GetEvictionPriority 9
        // ID3D11Texture2D : ID3D11Resource     GetDesc 10
        public const int ID3D11Texture2D_GetDesc = 10;
    }

    // Vtable delegate signatures (stdcall == the single x64 calling convention; 'this' is first arg).
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal delegate int QueryInterfaceFn(IntPtr self, ref Guid riid, out IntPtr ppv);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal delegate uint ReleaseFn(IntPtr self);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal delegate int EnumAdapters1Fn(IntPtr self, uint index, out IntPtr adapter);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal unsafe delegate int AdapterGetDesc1Fn(IntPtr self, DXGI_ADAPTER_DESC1* desc);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal delegate int EnumOutputsFn(IntPtr self, uint index, out IntPtr output);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal unsafe delegate int OutputGetDescFn(IntPtr self, DXGI_OUTPUT_DESC* desc);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal delegate int DuplicateOutputFn(IntPtr self, IntPtr device, out IntPtr duplication);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal unsafe delegate void DuplGetDescFn(IntPtr self, DXGI_OUTDUPL_DESC* desc);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal unsafe delegate int AcquireNextFrameFn(IntPtr self, uint timeoutMs, DXGI_OUTDUPL_FRAME_INFO* info, out IntPtr resource);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal unsafe delegate int GetFrameDirtyRectsFn(IntPtr self, uint bufferSize, RECT* buffer, out uint requiredSize);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal unsafe delegate int GetFrameMoveRectsFn(IntPtr self, uint bufferSize, DXGI_OUTDUPL_MOVE_RECT* buffer, out uint requiredSize);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal delegate int ReleaseFrameFn(IntPtr self);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal unsafe delegate int CreateTexture2DFn(IntPtr self, D3D11_TEXTURE2D_DESC* desc, IntPtr initialData, out IntPtr texture);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal unsafe delegate int MapFn(IntPtr self, IntPtr resource, uint subresource, int mapType, uint mapFlags, D3D11_MAPPED_SUBRESOURCE* mapped);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal delegate void UnmapFn(IntPtr self, IntPtr resource, uint subresource);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal unsafe delegate void CopySubresourceRegionFn(IntPtr self, IntPtr dst, uint dstSubresource, uint dstX, uint dstY, uint dstZ, IntPtr src, uint srcSubresource, D3D11_BOX* srcBox);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal delegate void CopyResourceFn(IntPtr self, IntPtr dst, IntPtr src);
    [UnmanagedFunctionPointer(CallingConvention.StdCall)]
    internal unsafe delegate void Texture2DGetDescFn(IntPtr self, D3D11_TEXTURE2D_DESC* desc);

    internal static class Com
    {
        static class Cache<T>
        {
            public static readonly Dictionary<long, T> Map = new Dictionary<long, T>();
        }

        /// <summary>Delegate for vtable slot 'slot' of COM object 'obj' (cached per function pointer).</summary>
        public static T Fn<T>(IntPtr obj, int slot) where T : class
        {
            if (obj == IntPtr.Zero) throw new ArgumentNullException("obj");
            IntPtr vtbl = Marshal.ReadIntPtr(obj);
            IntPtr fp = Marshal.ReadIntPtr(vtbl, slot * IntPtr.Size);
            long key = fp.ToInt64();
            Dictionary<long, T> map = Cache<T>.Map;
            lock (map)
            {
                T d;
                if (!map.TryGetValue(key, out d))
                {
                    d = (T)(object)Marshal.GetDelegateForFunctionPointer(fp, typeof(T));
                    map[key] = d;
                }
                return d;
            }
        }

        public static void Release(ref IntPtr p)
        {
            if (p != IntPtr.Zero)
            {
                Fn<ReleaseFn>(p, Slots.IUnknown_Release)(p);
                p = IntPtr.Zero;
            }
        }

        public static int QueryInterface(IntPtr obj, Guid iid, out IntPtr result)
        {
            return Fn<QueryInterfaceFn>(obj, Slots.IUnknown_QueryInterface)(obj, ref iid, out result);
        }
    }

    internal static unsafe class Native
    {
        public const int D3D_DRIVER_TYPE_UNKNOWN = 0;
        public const uint D3D11_SDK_VERSION = 7;
        public const uint DXGI_FORMAT_B8G8R8A8_UNORM = 87;
        public const uint DXGI_FORMAT_B8G8R8A8_UNORM_SRGB = 91;
        public const uint D3D11_USAGE_STAGING = 3;
        public const uint D3D11_CPU_ACCESS_READ = 0x20000;
        public const int D3D11_MAP_READ = 1;

        public const int ENUM_CURRENT_SETTINGS = -1;
        public const uint DM_BITSPERPEL = 0x00040000;
        public const uint DM_PELSWIDTH = 0x00080000;
        public const uint DM_PELSHEIGHT = 0x00100000;
        public const uint DM_DISPLAYFREQUENCY = 0x00400000;
        public const uint CDS_UPDATEREGISTRY = 0x00000001;
        public const int DISP_CHANGE_SUCCESSFUL = 0;
        public const int DISP_CHANGE_RESTART = 1;

        public const uint CREATE_WAITABLE_TIMER_HIGH_RESOLUTION = 0x00000002;
        public const uint TIMER_ALL_ACCESS = 0x001F0003;

        public const uint GENERIC_READ = 0x80000000;
        public const uint GENERIC_WRITE = 0x40000000;
        public const uint FILE_SHARE_READ = 0x00000001;
        public const uint FILE_SHARE_WRITE = 0x00000002;
        public const uint OPEN_EXISTING = 3;
        public const uint FILE_ATTRIBUTE_NORMAL = 0x00000080;
        public const uint DIGCF_PRESENT = 0x00000002;
        public const uint DIGCF_DEVICEINTERFACE = 0x00000010;
        public const uint PAGE_READWRITE = 0x04;
        public const uint FILE_MAP_ALL_ACCESS = 0x000F001F;
        public const int ERROR_INVALID_DATA = 13;
        public const int ERROR_NO_MORE_ITEMS = 259;
        public const int SP_DEVICE_INTERFACE_DETAIL_DATA_W_CB_SIZE = 8;
        public const byte IVSHMEM_CACHE_NONCACHED = 0;
        public const byte IVSHMEM_CACHE_WRITECOMBINED = 2;
        public const uint IOCTL_IVSHMEM_REQUEST_PEERID = 0x222000;
        public const uint IOCTL_IVSHMEM_REQUEST_SIZE = 0x222004;
        public const uint IOCTL_IVSHMEM_REQUEST_MMAP = 0x222008;
        public const uint IOCTL_IVSHMEM_RELEASE_MMAP = 0x22200C;
        public static readonly IntPtr INVALID_HANDLE_VALUE = new IntPtr(-1);

        [DllImport("dxgi.dll", ExactSpelling = true)]
        public static extern int CreateDXGIFactory1(ref Guid riid, out IntPtr factory);

        [DllImport("d3d11.dll", ExactSpelling = true)]
        public static extern int D3D11CreateDevice(IntPtr adapter, int driverType, IntPtr software, uint flags,
            IntPtr featureLevels, uint featureLevelCount, uint sdkVersion,
            out IntPtr device, out int featureLevel, out IntPtr immediateContext);

        [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
        public static extern bool EnumDisplaySettingsW(string deviceName, int modeNum, DEVMODEW* devMode);

        [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
        public static extern int ChangeDisplaySettingsExW(string deviceName, DEVMODEW* devMode, IntPtr hwnd,
            uint flags, IntPtr lParam);

        [DllImport("user32.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
        public static extern bool EnumDisplayDevicesW(string device, uint devNum, DISPLAY_DEVICEW* displayDevice,
            uint flags);

        [DllImport("user32.dll", ExactSpelling = true)]
        static extern bool SetProcessDpiAwarenessContext(IntPtr value);

        [DllImport("user32.dll", ExactSpelling = true)]
        static extern bool SetProcessDPIAware();

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
        public static extern IntPtr CreateWaitableTimerExW(IntPtr attributes, string name, uint flags, uint access);

        [DllImport("kernel32.dll", ExactSpelling = true, SetLastError = true)]
        public static extern bool SetWaitableTimer(IntPtr timer, ref long dueTime, int period, IntPtr completion,
            IntPtr arg, bool resume);

        [DllImport("kernel32.dll", ExactSpelling = true)]
        public static extern uint WaitForSingleObject(IntPtr handle, uint milliseconds);

        [DllImport("kernel32.dll", ExactSpelling = true)]
        public static extern bool CloseHandle(IntPtr handle);

        [DllImport("kernel32.dll", ExactSpelling = true, SetLastError = true)]
        public static extern bool ProcessIdToSessionId(uint processId, out uint sessionId);

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
        public static extern IntPtr CreateFileW(string name, uint access, uint share, IntPtr security,
            uint creationDisposition, uint flagsAndAttributes, IntPtr templateFile);

        [DllImport("kernel32.dll", ExactSpelling = true, SetLastError = true)]
        public static extern bool GetFileSizeEx(IntPtr file, out long size);

        [DllImport("kernel32.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
        public static extern IntPtr CreateFileMappingW(IntPtr file, IntPtr security, uint protection,
            uint maximumSizeHigh, uint maximumSizeLow, string name);

        [DllImport("kernel32.dll", ExactSpelling = true, SetLastError = true)]
        public static extern IntPtr MapViewOfFile(IntPtr fileMapping, uint desiredAccess,
            uint fileOffsetHigh, uint fileOffsetLow, UIntPtr bytesToMap);

        [DllImport("kernel32.dll", ExactSpelling = true)]
        public static extern bool UnmapViewOfFile(IntPtr address);

        [DllImport("kernel32.dll", ExactSpelling = true, SetLastError = true)]
        public static extern bool DeviceIoControl(IntPtr device, uint controlCode, void* input, uint inputSize,
            void* output, uint outputSize, out uint bytesReturned, IntPtr overlapped);

        [DllImport("setupapi.dll", EntryPoint = "SetupDiGetClassDevsW", CharSet = CharSet.Unicode,
            ExactSpelling = true, SetLastError = true)]
        public static extern IntPtr SetupDiGetClassDevs(ref Guid classGuid, IntPtr enumerator,
            IntPtr parentWindow, uint flags);

        [DllImport("setupapi.dll", ExactSpelling = true, SetLastError = true)]
        public static extern bool SetupDiEnumDeviceInterfaces(IntPtr deviceInfoSet, IntPtr deviceInfoData,
            ref Guid interfaceClassGuid, uint memberIndex, ref SP_DEVICE_INTERFACE_DATA deviceInterfaceData);

        [DllImport("setupapi.dll", CharSet = CharSet.Unicode, ExactSpelling = true, SetLastError = true)]
        public static extern bool SetupDiGetDeviceInterfaceDetailW(IntPtr deviceInfoSet,
            ref SP_DEVICE_INTERFACE_DATA deviceInterfaceData, IntPtr detailData, uint detailDataSize,
            out uint requiredSize, IntPtr deviceInfoData);

        [DllImport("setupapi.dll", ExactSpelling = true)]
        public static extern bool SetupDiDestroyDeviceInfoList(IntPtr deviceInfoSet);

        [DllImport("winmm.dll", ExactSpelling = true)]
        public static extern uint timeBeginPeriod(uint uPeriod);

        [DllImport("winmm.dll", ExactSpelling = true)]
        public static extern uint timeEndPeriod(uint uPeriod);

        public static bool IsWindows
        {
            get { return Environment.OSVersion.Platform == PlatformID.Win32NT; }
        }

        /// <summary>Per-monitor-v2 DPI awareness so modes / coordinates are never DPI-virtualized.</summary>
        public static void EnableDpiAwareness()
        {
            try
            {
                if (SetProcessDpiAwarenessContext(new IntPtr(-4))) return;   // PER_MONITOR_AWARE_V2
            }
            catch (EntryPointNotFoundException)
            {
            }
            try
            {
                SetProcessDPIAware();
            }
            catch (EntryPointNotFoundException)
            {
            }
        }

        public static string Str(ushort* p, int max)
        {
            return Str((char*)p, max);
        }

        public static string Str(char* p, int max)
        {
            int n = 0;
            while (n < max && p[n] != '\0') n++;
            return new string(p, 0, n);
        }
    }

    // =============================================================================================
    // Display / output enumeration, selection and mode switching
    // =============================================================================================
    internal sealed class OutputInfo
    {
        public int FlatIndex;
        public int AdapterIndex;
        public int OutputIndex;
        public string AdapterName;
        public string DeviceName;      // e.g. \\.\DISPLAY2
        public string DisplayString;   // adapter DeviceString | DeviceID | monitor string
        public int Left, Top, Right, Bottom;
        public bool Attached;
        public uint Rotation;
        public int RefreshHz;
        public bool IsVdd;

        public int Width
        {
            get { return Right - Left; }
        }

        public int Height
        {
            get { return Bottom - Top; }
        }

        public override string ToString()
        {
            return string.Format("#{0} {1} {2}x{3}@{4}Hz{5}{6} adapter=\"{7}\" display=\"{8}\"",
                FlatIndex, DeviceName, Width, Height, RefreshHz, Attached ? "" : " (detached)",
                IsVdd ? " [VDD]" : "", AdapterName, DisplayString);
        }
    }

    internal static unsafe class Displays
    {
        static readonly string[] VddKeywords =
        {
            "virtual display driver", "mttvdd", "mikethetech", "iddsampledriver", "virtual display"
        };

        public static int Enumerate(out List<OutputInfo> list)
        {
            List<string> adapters;
            return Enumerate(out list, out adapters);
        }

        public static int Enumerate(out List<OutputInfo> list, out List<string> adapters)
        {
            list = new List<OutputInfo>();
            adapters = new List<string>();
            IntPtr factory;
            Guid iid = Guids.IDXGIFactory1;
            int hr = Native.CreateDXGIFactory1(ref iid, out factory);
            if (hr < 0) return hr;
            try
            {
                for (uint a = 0; ; a++)
                {
                    IntPtr adapter;
                    hr = Com.Fn<EnumAdapters1Fn>(factory, Slots.IDXGIFactory1_EnumAdapters1)(factory, a, out adapter);
                    if (hr == HResults.DXGI_ERROR_NOT_FOUND) break;
                    if (hr < 0) return hr;
                    try
                    {
                        DXGI_ADAPTER_DESC1 ad;
                        string adapterName = "?";
                        if (Com.Fn<AdapterGetDesc1Fn>(adapter, Slots.IDXGIAdapter1_GetDesc1)(adapter, &ad) >= 0)
                            adapterName = Native.Str(ad.Description, 128);
                        adapters.Add(adapterName);

                        for (uint o = 0; ; o++)
                        {
                            IntPtr output;
                            hr = Com.Fn<EnumOutputsFn>(adapter, Slots.IDXGIAdapter_EnumOutputs)(adapter, o, out output);
                            if (hr < 0) break;   // DXGI_ERROR_NOT_FOUND terminates the list
                            try
                            {
                                DXGI_OUTPUT_DESC od;
                                if (Com.Fn<OutputGetDescFn>(output, Slots.IDXGIOutput_GetDesc)(output, &od) < 0) continue;
                                OutputInfo info = new OutputInfo();
                                info.FlatIndex = list.Count;
                                info.AdapterIndex = (int)a;
                                info.OutputIndex = (int)o;
                                info.AdapterName = adapterName;
                                info.DeviceName = Native.Str(od.DeviceName, 32);
                                info.Left = od.Left;
                                info.Top = od.Top;
                                info.Right = od.Right;
                                info.Bottom = od.Bottom;
                                info.Attached = od.AttachedToDesktop != 0;
                                info.Rotation = od.Rotation;
                                info.RefreshHz = CurrentRefresh(info.DeviceName);
                                info.DisplayString = DescribeDisplay(info.DeviceName);
                                string hay = (info.AdapterName + " | " + info.DisplayString).ToLowerInvariant();
                                for (int k = 0; k < VddKeywords.Length; k++)
                                    if (hay.Contains(VddKeywords[k])) info.IsVdd = true;
                                list.Add(info);
                            }
                            finally
                            {
                                Com.Release(ref output);
                            }
                        }
                    }
                    finally
                    {
                        Com.Release(ref adapter);
                    }
                }
                return HResults.S_OK;
            }
            finally
            {
                Com.Release(ref factory);
            }
        }

        public static int CurrentRefresh(string deviceName)
        {
            DEVMODEW dm = new DEVMODEW();
            dm.dmSize = (ushort)sizeof(DEVMODEW);
            if (Native.EnumDisplaySettingsW(deviceName, Native.ENUM_CURRENT_SETTINGS, &dm))
                return (int)dm.dmDisplayFrequency;
            return 0;
        }

        static string DescribeDisplay(string deviceName)
        {
            StringBuilder sb = new StringBuilder();
            DISPLAY_DEVICEW dd = new DISPLAY_DEVICEW();
            for (uint i = 0; i < 64; i++)
            {
                dd.cb = (uint)sizeof(DISPLAY_DEVICEW);
                if (!Native.EnumDisplayDevicesW(null, i, &dd, 0)) break;
                if (string.Equals(Native.Str(dd.DeviceName, 32), deviceName, StringComparison.OrdinalIgnoreCase))
                {
                    sb.Append(Native.Str(dd.DeviceString, 128));
                    sb.Append(" | ");
                    sb.Append(Native.Str(dd.DeviceID, 128));
                    break;
                }
            }
            DISPLAY_DEVICEW mon = new DISPLAY_DEVICEW();
            mon.cb = (uint)sizeof(DISPLAY_DEVICEW);
            if (Native.EnumDisplayDevicesW(deviceName, 0, &mon, 0))
            {
                sb.Append(" | ");
                sb.Append(Native.Str(mon.DeviceString, 128));
            }
            return sb.ToString();
        }

        /// <summary>auto: sticky device if still attached, else VDD > highest Hz > largest area, else #0.
        /// N: flat index. Otherwise a device name (DISPLAY2 or \\.\DISPLAY2) or adapter/monitor substring.</summary>
        public static OutputInfo Select(List<OutputInfo> outs, string spec, string sticky, out string why)
        {
            why = null;
            if (outs.Count == 0)
            {
                why = "no DXGI outputs found";
                return null;
            }
            if (string.Equals(spec, "auto", StringComparison.OrdinalIgnoreCase))
            {
                if (sticky != null)
                {
                    foreach (OutputInfo o in outs)
                        if (o.Attached && string.Equals(o.DeviceName, sticky, StringComparison.OrdinalIgnoreCase))
                            return o;
                }
                OutputInfo best = null;
                long bestScore = long.MinValue;
                foreach (OutputInfo o in outs)
                {
                    if (!o.Attached) continue;
                    long area = Math.Min((long)o.Width * o.Height / 1024, (1L << 20) - 1);
                    long score = (o.IsVdd ? 1L << 40 : 0) + ((long)Math.Max(0, o.RefreshHz) << 20) + area;
                    if (score > bestScore)
                    {
                        bestScore = score;
                        best = o;
                    }
                }
                return best ?? outs[0];
            }

            int idx;
            if (int.TryParse(spec, out idx))
            {
                if (idx >= 0 && idx < outs.Count) return outs[idx];
                why = "output index " + idx + " out of range (0.." + (outs.Count - 1) + ")";
                return null;
            }

            foreach (OutputInfo o in outs)
            {
                if (string.Equals(o.DeviceName, spec, StringComparison.OrdinalIgnoreCase) ||
                    o.DeviceName.EndsWith("\\" + spec, StringComparison.OrdinalIgnoreCase))
                    return o;
            }
            string lower = spec.ToLowerInvariant();
            foreach (OutputInfo o in outs)
            {
                if ((o.AdapterName + " | " + o.DisplayString).ToLowerInvariant().Contains(lower))
                    return o;
            }
            why = "no output matches '" + spec + "'";
            return null;
        }

        /// <summary>Switch deviceName to width x height at the best refresh rate:
        /// --fps target, then 120 Hz, then the highest available. Falls back to the nearest size.</summary>
        public static bool ApplyResize(string deviceName, int width, int height, int preferredHz)
        {
            if (!Sqff.IsValidResize((uint)width, (uint)height))
            {
                Log.Info("resize {0}x{1} ignored (valid range is 64..{2} per dimension)", width, height, Sqff.MaxDim);
                return false;
            }
            DEVMODEW dm = new DEVMODEW();
            int bestIndex = -1;
            long bestScore = long.MinValue;
            for (int i = 0; i < 4096; i++)
            {
                dm.dmSize = (ushort)sizeof(DEVMODEW);
                dm.dmDriverExtra = 0;
                if (!Native.EnumDisplaySettingsW(deviceName, i, &dm)) break;
                if (dm.dmBitsPerPel != 0 && dm.dmBitsPerPel != 32) continue;
                long dist = Math.Abs((long)dm.dmPelsWidth - width) + Math.Abs((long)dm.dmPelsHeight - height);
                int hz = (int)dm.dmDisplayFrequency;
                long hzScore = hz == preferredHz ? 100000 : hz == 120 ? 50000 : hz;
                long score = -dist * 1000000 + hzScore;
                if (score > bestScore)
                {
                    bestScore = score;
                    bestIndex = i;
                }
            }
            if (bestIndex < 0)
            {
                Log.Info("resize: no display modes enumerated for {0}", deviceName);
                return false;
            }

            DEVMODEW target = new DEVMODEW();
            target.dmSize = (ushort)sizeof(DEVMODEW);
            if (!Native.EnumDisplaySettingsW(deviceName, bestIndex, &target)) return false;
            if (target.dmPelsWidth != width || target.dmPelsHeight != height)
                Log.Info("resize: {0}x{1} not offered by {2}; using nearest mode {3}x{4} " +
                         "(add the resolution to the VDD settings to get an exact match)",
                    width, height, deviceName, target.dmPelsWidth, target.dmPelsHeight);

            DEVMODEW cur = new DEVMODEW();
            cur.dmSize = (ushort)sizeof(DEVMODEW);
            if (Native.EnumDisplaySettingsW(deviceName, Native.ENUM_CURRENT_SETTINGS, &cur) &&
                cur.dmPelsWidth == target.dmPelsWidth && cur.dmPelsHeight == target.dmPelsHeight &&
                cur.dmDisplayFrequency == target.dmDisplayFrequency)
            {
                Log.Info("resize: {0} already at {1}x{2}@{3}Hz", deviceName, cur.dmPelsWidth, cur.dmPelsHeight,
                    cur.dmDisplayFrequency);
                return true;
            }

            target.dmFields = Native.DM_PELSWIDTH | Native.DM_PELSHEIGHT | Native.DM_DISPLAYFREQUENCY;
            if (target.dmBitsPerPel != 0) target.dmFields |= Native.DM_BITSPERPEL;
            int rc = Native.ChangeDisplaySettingsExW(deviceName, &target, IntPtr.Zero, Native.CDS_UPDATEREGISTRY,
                IntPtr.Zero);
            Log.Info("resize: {0} -> {1}x{2}@{3}Hz: {4}", deviceName, target.dmPelsWidth, target.dmPelsHeight,
                target.dmDisplayFrequency, rc == Native.DISP_CHANGE_SUCCESSFUL ? "ok" : "DISP_CHANGE code " + rc);
            return rc == Native.DISP_CHANGE_SUCCESSFUL || rc == Native.DISP_CHANGE_RESTART;
        }
    }

    // =============================================================================================
    // DXGI Desktop Duplication
    // =============================================================================================
    internal enum CaptureStatus
    {
        Frame,
        Timeout,
        NoChange,
        Lost
    }

    internal sealed unsafe class Duplicator : IDisposable
    {
        const int StagingRingSize = 2;

        IntPtr device, context, dupl;
        readonly IntPtr[] stagingRing = new IntPtr[StagingRingSize];
        int stagingIdx;
        int lastValidStagingIdx = -1;
        uint stagingW, stagingH, stagingFormat;
        bool stagingValid;

        AcquireNextFrameFn acquire;
        GetFrameDirtyRectsFn getDirty;
        GetFrameMoveRectsFn getMove;
        ReleaseFrameFn releaseFrame;
        MapFn map;
        UnmapFn unmap;
        CopyResourceFn copyResource;
        CopySubresourceRegionFn copyRegion;

        IntPtr moveBuf, dirtyBuf;
        uint metaCap;
        readonly RectList rects = new RectList(256);

        public volatile string DeviceName;
        public int Width, Height, RefreshHz;
        public uint Rotation;
        public int LastHr;
        public string LastOp;
        public long LastAcquireTicks;
        public SqshPublisher ShmPublisher;

        public bool IsReady
        {
            get { return dupl != IntPtr.Zero; }
        }

        public bool StagingValid
        {
            get { return stagingValid; }
        }

        public int Init(Options opts, string sticky, out string message)
        {
            Reset();
            message = null;
            List<OutputInfo> outs;
            int hr = Displays.Enumerate(out outs);
            if (hr < 0)
            {
                message = "DXGI enumeration failed: " + HResults.Name(hr);
                return hr;
            }
            OutputInfo sel = Displays.Select(outs, opts.Output, sticky, out message);
            if (sel == null) return HResults.E_FAIL;

            IntPtr factory = IntPtr.Zero, adapter = IntPtr.Zero, output = IntPtr.Zero, output1 = IntPtr.Zero;
            try
            {
                Guid iid = Guids.IDXGIFactory1;
                hr = Native.CreateDXGIFactory1(ref iid, out factory);
                if (hr < 0) { message = "CreateDXGIFactory1: " + HResults.Name(hr); return hr; }
                hr = Com.Fn<EnumAdapters1Fn>(factory, Slots.IDXGIFactory1_EnumAdapters1)(factory,
                    (uint)sel.AdapterIndex, out adapter);
                if (hr < 0) { message = "EnumAdapters1: " + HResults.Name(hr); return hr; }
                hr = Com.Fn<EnumOutputsFn>(adapter, Slots.IDXGIAdapter_EnumOutputs)(adapter,
                    (uint)sel.OutputIndex, out output);
                if (hr < 0) { message = "EnumOutputs: " + HResults.Name(hr); return hr; }

                DXGI_OUTPUT_DESC od;
                hr = Com.Fn<OutputGetDescFn>(output, Slots.IDXGIOutput_GetDesc)(output, &od);
                if (hr < 0) { message = "IDXGIOutput::GetDesc: " + HResults.Name(hr); return hr; }
                string name = Native.Str(od.DeviceName, 32);
                if (!string.Equals(name, sel.DeviceName, StringComparison.OrdinalIgnoreCase))
                {
                    message = "output list changed during init";
                    return HResults.DXGI_ERROR_INVALID_CALL;
                }

                hr = Com.QueryInterface(output, Guids.IDXGIOutput1, out output1);
                if (hr < 0) { message = "QueryInterface(IDXGIOutput1): " + HResults.Name(hr); return hr; }

                int featureLevel;
                hr = Native.D3D11CreateDevice(adapter, Native.D3D_DRIVER_TYPE_UNKNOWN, IntPtr.Zero, 0, IntPtr.Zero, 0,
                    Native.D3D11_SDK_VERSION, out device, out featureLevel, out context);
                if (hr < 0) { message = "D3D11CreateDevice: " + HResults.Name(hr); Reset(); return hr; }

                hr = Com.Fn<DuplicateOutputFn>(output1, Slots.IDXGIOutput1_DuplicateOutput)(output1, device, out dupl);
                if (hr < 0) { message = "DuplicateOutput: " + HResults.Name(hr); Reset(); return hr; }

                DXGI_OUTDUPL_DESC dd;
                Com.Fn<DuplGetDescFn>(dupl, Slots.IDXGIOutputDuplication_GetDesc)(dupl, &dd);
                Width = (int)dd.Width;
                Height = (int)dd.Height;
                Rotation = dd.Rotation;
                RefreshHz = dd.RefreshDenominator != 0
                    ? (int)Math.Round((double)dd.RefreshNumerator / dd.RefreshDenominator)
                    : sel.RefreshHz;
                DeviceName = sel.DeviceName;

                acquire = Com.Fn<AcquireNextFrameFn>(dupl, Slots.IDXGIOutputDuplication_AcquireNextFrame);
                getDirty = Com.Fn<GetFrameDirtyRectsFn>(dupl, Slots.IDXGIOutputDuplication_GetFrameDirtyRects);
                getMove = Com.Fn<GetFrameMoveRectsFn>(dupl, Slots.IDXGIOutputDuplication_GetFrameMoveRects);
                releaseFrame = Com.Fn<ReleaseFrameFn>(dupl, Slots.IDXGIOutputDuplication_ReleaseFrame);
                map = Com.Fn<MapFn>(context, Slots.ID3D11DeviceContext_Map);
                unmap = Com.Fn<UnmapFn>(context, Slots.ID3D11DeviceContext_Unmap);
                copyResource = Com.Fn<CopyResourceFn>(context, Slots.ID3D11DeviceContext_CopyResource);
                copyRegion = Com.Fn<CopySubresourceRegionFn>(context, Slots.ID3D11DeviceContext_CopySubresourceRegion);

                message = string.Format("duplicating {0} ({1}x{2}@{3}Hz, feature level 0x{4:X}{5}{6})",
                    sel.DeviceName, Width, Height, RefreshHz, featureLevel, sel.IsVdd ? ", VDD" : "",
                    (Rotation > 1) ? ", rotated output: image is unrotated" : "");
                return HResults.S_OK;
            }
            finally
            {
                Com.Release(ref output1);
                Com.Release(ref output);
                Com.Release(ref adapter);
                Com.Release(ref factory);
            }
        }

        /// <summary>Acquire the next desktop frame; on Frame, 'frame' holds packed TCP tiles or SQSH
        /// tile metadata after a direct publish. The DXGI frame is always released before this returns.</summary>
        public CaptureStatus Capture(uint timeoutMs, bool forceFull, CapturedFrame frame)
        {
            DXGI_OUTDUPL_FRAME_INFO info;
            IntPtr resource;
            int hr = acquire(dupl, timeoutMs, &info, out resource);
            if (hr == HResults.DXGI_ERROR_WAIT_TIMEOUT) return CaptureStatus.Timeout;
            if (hr < 0) return Fail(hr, "AcquireNextFrame");
            LastAcquireTicks = Stopwatch.GetTimestamp();
            bool frameReleased = false;
            CaptureStatus status;
            try
            {
                status = ProcessFrame(ref info, ref resource, ref frameReleased, forceFull, frame);
            }
            finally
            {
                Com.Release(ref resource);
                if (!frameReleased)
                {
                    int rh = releaseFrame(dupl);
                    if (rh < 0) status = Fail(rh, "ReleaseFrame");
                }
            }
            return status;
        }

        CaptureStatus ProcessFrame(ref DXGI_OUTDUPL_FRAME_INFO info, ref IntPtr resource, ref bool frameReleased,
            bool forceFull, CapturedFrame frame)
        {
            bool full = forceFull || !stagingValid;
            if (!full && info.LastPresentTime == 0) return CaptureStatus.NoChange;   // pointer-only update

            int targetIdx;
            IntPtr targetStaging;
            IntPtr tex;
            int hr = Com.QueryInterface(resource, Guids.ID3D11Texture2D, out tex);
            if (hr < 0) return Fail(hr, "QueryInterface(ID3D11Texture2D)");
            try
            {
                D3D11_TEXTURE2D_DESC td;
                Com.Fn<Texture2DGetDescFn>(tex, Slots.ID3D11Texture2D_GetDesc)(tex, &td);
                if (td.Format != Native.DXGI_FORMAT_B8G8R8A8_UNORM && td.Format != Native.DXGI_FORMAT_B8G8R8A8_UNORM_SRGB)
                    return Fail(HResults.DXGI_ERROR_UNSUPPORTED, "desktop format " + td.Format + " (expected BGRA8)");
                bool recreated;
                hr = EnsureStaging(ref td, out recreated);
                if (hr < 0) return Fail(hr, "CreateTexture2D(staging)");
                if (recreated) full = true;

                int w = (int)td.Width, h = (int)td.Height;
                rects.Clear();
                if (!full)
                {
                    if (info.TotalMetadataBufferSize == 0)
                    {
                        full = true;
                    }
                    else
                    {
                        hr = ReadDirtyRegions(info.TotalMetadataBufferSize);
                        if (hr < 0) return Fail(hr, "GetFrameMove/DirtyRects");
                        if (rects.Count == 0) return CaptureStatus.NoChange;
                        full = RectMerger.Normalize(rects, w, h);
                        if (rects.Count == 0) return CaptureStatus.NoChange;
                    }
                }

                // SQSH v2 rotates 3 shared-memory slots and copies a complete frame into each slot,
                // so ping-ponging a 2-slot DXGI staging ring with CopyResource keeps every staging
                // slot self-contained and avoids single-staging driver hazards on back-to-back frames.
                bool useFullRingCopy = full || (ShmPublisher != null && ShmPublisher.WillUseV2(w, h));
                if (useFullRingCopy)
                {
                    targetIdx = (stagingIdx + 1) % StagingRingSize;
                    targetStaging = stagingRing[targetIdx];
                    if (full)
                    {
                        rects.Clear();
                        rects.Add(0, 0, w, h);
                    }
                    copyResource(context, targetStaging, tex);
                }
                else
                {
                    targetIdx = lastValidStagingIdx >= 0 ? lastValidStagingIdx : 0;
                    targetStaging = stagingRing[targetIdx];
                    D3D11_BOX box;
                    box.Front = 0;
                    box.Back = 1;
                    for (int i = 0; i < rects.Count; i++)
                    {
                        box.Left = (uint)rects.X0[i];
                        box.Top = (uint)rects.Y0[i];
                        box.Right = (uint)rects.X1[i];
                        box.Bottom = (uint)rects.Y1[i];
                        copyRegion(context, targetStaging, 0, box.Left, box.Top, 0, tex, 0, &box);
                    }
                }
            }
            finally
            {
                Com.Release(ref tex);
            }

            if (ShmPublisher == null)
                frame.BuildTiles(rects, (int)stagingW, (int)stagingH, full);
            else
                frame.BuildTilesForPublish(rects, (int)stagingW, (int)stagingH, full);

            D3D11_MAPPED_SUBRESOURCE m;
            hr = map(context, targetStaging, 0, Native.D3D11_MAP_READ, 0, &m);
            if (hr < 0)
            {
                stagingValid = false;
                lastValidStagingIdx = -1;
                return Fail(hr, "Map(staging)");
            }
            bool published = true;
            try
            {
                // GPU copy into targetStaging is now complete; release the DXGI desktop surface
                // before the CPU copy into BAR2 / TCP packing so DWM can advance immediately.
                Com.Release(ref resource);
                frameReleased = true;
                int rh = releaseFrame(dupl);
                if (rh < 0) return Fail(rh, "ReleaseFrame");

                if (ShmPublisher == null)
                    frame.PackFrom((byte*)m.pData, (int)m.RowPitch);
                else
                    published = ShmPublisher.Publish(frame, (byte*)m.pData, (int)m.RowPitch);
            }
            finally
            {
                unmap(context, targetStaging, 0);
            }
            stagingIdx = targetIdx;
            lastValidStagingIdx = targetIdx;
            stagingValid = true;
            return published ? CaptureStatus.Frame : CaptureStatus.NoChange;
        }

        /// <summary>Re-send the current image without a new DXGI frame (the latest staging slot mirrors
        /// the complete desktop image).</summary>
        public bool CaptureFromStaging(CapturedFrame frame)
        {
            int idx = lastValidStagingIdx;
            if (!stagingValid || idx < 0 || idx >= StagingRingSize || stagingRing[idx] == IntPtr.Zero) return false;
            IntPtr srcStaging = stagingRing[idx];
            rects.Clear();
            rects.Add(0, 0, (int)stagingW, (int)stagingH);
            int hr;
            bool published = true;
            if (ShmPublisher == null)
            {
                frame.BuildTiles(rects, (int)stagingW, (int)stagingH, true);
                hr = MapAndPack(srcStaging, frame);
            }
            else
            {
                frame.BuildTilesForPublish(rects, (int)stagingW, (int)stagingH, true);
                hr = MapAndPublish(srcStaging, frame, out published);
            }
            if (hr < 0)
            {
                Fail(hr, "Map(staging)");
                stagingValid = false;
                lastValidStagingIdx = -1;
                return false;
            }
            return published;
        }

        int MapAndPack(IntPtr srcStaging, CapturedFrame frame)
        {
            D3D11_MAPPED_SUBRESOURCE m;
            int hr = map(context, srcStaging, 0, Native.D3D11_MAP_READ, 0, &m);
            if (hr < 0) return hr;
            try
            {
                frame.PackFrom((byte*)m.pData, (int)m.RowPitch);
            }
            finally
            {
                unmap(context, srcStaging, 0);
            }
            return HResults.S_OK;
        }

        int MapAndPublish(IntPtr srcStaging, CapturedFrame frame, out bool published)
        {
            published = false;
            D3D11_MAPPED_SUBRESOURCE m;
            int hr = map(context, srcStaging, 0, Native.D3D11_MAP_READ, 0, &m);
            if (hr < 0) return hr;
            try
            {
                published = ShmPublisher.Publish(frame, (byte*)m.pData, (int)m.RowPitch);
            }
            finally
            {
                unmap(context, srcStaging, 0);
            }
            return HResults.S_OK;
        }

        int ReadDirtyRegions(uint totalMeta)
        {
            EnsureMeta(totalMeta);
            uint required;
            int hr = getMove(dupl, metaCap, (DXGI_OUTDUPL_MOVE_RECT*)moveBuf, out required);
            if (hr == HResults.DXGI_ERROR_MORE_DATA)
            {
                EnsureMeta(required);
                hr = getMove(dupl, metaCap, (DXGI_OUTDUPL_MOVE_RECT*)moveBuf, out required);
            }
            if (hr < 0) return hr;
            DXGI_OUTDUPL_MOVE_RECT* mv = (DXGI_OUTDUPL_MOVE_RECT*)moveBuf;
            int moves = (int)(required / (uint)sizeof(DXGI_OUTDUPL_MOVE_RECT));
            for (int i = 0; i < moves; i++)
                rects.Add(mv[i].DestLeft, mv[i].DestTop, mv[i].DestRight, mv[i].DestBottom);

            hr = getDirty(dupl, metaCap, (RECT*)dirtyBuf, out required);
            if (hr == HResults.DXGI_ERROR_MORE_DATA)
            {
                EnsureMeta(required);
                hr = getDirty(dupl, metaCap, (RECT*)dirtyBuf, out required);
            }
            if (hr < 0) return hr;
            RECT* dr = (RECT*)dirtyBuf;
            int dirty = (int)(required / (uint)sizeof(RECT));
            for (int i = 0; i < dirty; i++)
                rects.Add(dr[i].Left, dr[i].Top, dr[i].Right, dr[i].Bottom);
            return HResults.S_OK;
        }

        void EnsureMeta(uint bytes)
        {
            if (bytes <= metaCap) return;
            uint cap = Math.Max(bytes, 64u * 1024u);
            if (moveBuf != IntPtr.Zero) Marshal.FreeHGlobal(moveBuf);
            if (dirtyBuf != IntPtr.Zero) Marshal.FreeHGlobal(dirtyBuf);
            moveBuf = Marshal.AllocHGlobal((int)cap);
            dirtyBuf = Marshal.AllocHGlobal((int)cap);
            metaCap = cap;
        }

        void ReleaseStagingRing()
        {
            for (int i = 0; i < StagingRingSize; i++)
                Com.Release(ref stagingRing[i]);
            stagingValid = false;
            lastValidStagingIdx = -1;
            stagingIdx = 0;
        }

        int EnsureStaging(ref D3D11_TEXTURE2D_DESC src, out bool recreated)
        {
            recreated = false;
            if (stagingRing[0] != IntPtr.Zero && stagingRing[1] != IntPtr.Zero &&
                stagingW == src.Width && stagingH == src.Height && stagingFormat == src.Format)
                return HResults.S_OK;
            ReleaseStagingRing();
            D3D11_TEXTURE2D_DESC d = new D3D11_TEXTURE2D_DESC();
            d.Width = src.Width;
            d.Height = src.Height;
            d.MipLevels = 1;
            d.ArraySize = 1;
            d.Format = src.Format;
            d.SampleCount = 1;
            d.SampleQuality = 0;
            d.Usage = Native.D3D11_USAGE_STAGING;
            d.BindFlags = 0;
            d.CPUAccessFlags = Native.D3D11_CPU_ACCESS_READ;
            d.MiscFlags = 0;
            CreateTexture2DFn createTex = Com.Fn<CreateTexture2DFn>(device, Slots.ID3D11Device_CreateTexture2D);
            for (int i = 0; i < StagingRingSize; i++)
            {
                IntPtr tex;
                int hr = createTex(device, &d, IntPtr.Zero, out tex);
                if (hr < 0)
                {
                    ReleaseStagingRing();
                    return hr;
                }
                stagingRing[i] = tex;
            }
            stagingW = src.Width;
            stagingH = src.Height;
            stagingFormat = src.Format;
            Width = (int)src.Width;
            Height = (int)src.Height;
            recreated = true;
            return HResults.S_OK;
        }

        CaptureStatus Fail(int hr, string op)
        {
            LastHr = hr;
            LastOp = op;
            if (hr == HResults.DXGI_ERROR_ACCESS_LOST && ShmPublisher != null) ShmPublisher.Invalidate();
            return CaptureStatus.Lost;
        }

        /// <summary>Release duplication, staging ring, context and device (called on any loss).</summary>
        public void Reset()
        {
            ReleaseStagingRing();
            Com.Release(ref dupl);
            Com.Release(ref context);
            Com.Release(ref device);
            stagingW = stagingH = stagingFormat = 0;
            acquire = null;
            getDirty = null;
            getMove = null;
            releaseFrame = null;
            map = null;
            unmap = null;
            copyResource = null;
            copyRegion = null;
        }

        public void Dispose()
        {
            Reset();
            if (moveBuf != IntPtr.Zero) Marshal.FreeHGlobal(moveBuf);
            if (dirtyBuf != IntPtr.Zero) Marshal.FreeHGlobal(dirtyBuf);
            moveBuf = dirtyBuf = IntPtr.Zero;
            metaCap = 0;
        }
    }

    // =============================================================================================
    // TCP session (one connection): synchronized sender + background reader thread
    // =============================================================================================
    internal sealed unsafe class Session : IDisposable
    {
        readonly Socket socket;
        readonly object sendLock = new object();
        readonly byte[] control = new byte[Sqff.HeaderSize];
        readonly Thread reader;
        readonly Action<int, int> onResize;
        readonly byte consoleIdx;
        volatile bool alive = true;

        public long LastSendTicks;
        public volatile bool CaptureSuspended;

        Session(Socket socket, byte consoleIdx, Action<int, int> onResize)
        {
            this.socket = socket;
            this.consoleIdx = consoleIdx;
            this.onResize = onResize;
            LastSendTicks = Stopwatch.GetTimestamp();
            reader = new Thread(ReaderLoop);
            reader.IsBackground = true;
            reader.Name = "sqff-reader";
            reader.Start();
        }

        public bool Alive
        {
            get { return alive; }
        }

        public static Session Connect(Options o, Action<int, int> onResize, out string error)
        {
            error = null;
            TcpClient client = null;
            try
            {
                IPAddress literal;
                bool v6 = IPAddress.TryParse(o.Host, out literal) && literal.AddressFamily == AddressFamily.InterNetworkV6;
                client = new TcpClient(v6 ? AddressFamily.InterNetworkV6 : AddressFamily.InterNetwork);
                client.NoDelay = true;
                client.SendBufferSize = 4 * 1024 * 1024;
                client.ReceiveBufferSize = 256 * 1024;
                IAsyncResult ar = client.BeginConnect(o.Host, o.Port, null, null);
                if (!ar.AsyncWaitHandle.WaitOne(3000))
                {
                    error = "connect timeout";
                    client.Close();
                    return null;
                }
                client.EndConnect(ar);
                Socket s = client.Client;
                s.NoDelay = true;
                s.SendTimeout = 10000;
                return new Session(s, (byte)o.ConsoleIdx, onResize);
            }
            catch (Exception e)
            {
                error = e.Message;
                if (client != null) client.Close();
                return null;
            }
        }

        public bool Send(byte[] buffer, int length)
        {
            if (!alive) return false;
            lock (sendLock)
            {
                try
                {
                    int off = 0;
                    while (off < length)
                    {
                        int n = socket.Send(buffer, off, length - off, SocketFlags.None);
                        if (n <= 0) throw new SocketException((int)SocketError.ConnectionReset);
                        off += n;
                    }
                    LastSendTicks = Stopwatch.GetTimestamp();
                    return true;
                }
                catch (Exception e)
                {
                    if (alive) Log.Info("send failed: {0}", e.Message);
                    Kill();
                    return false;
                }
            }
        }

        public bool SendHeartbeat(uint seq)
        {
            if (CaptureSuspended) return false;
            return SendHeartbeat(seq, 0);
        }

        public bool SendHeartbeat(uint seq, byte flags)
        {
            lock (sendLock)
            {
                fixed (byte* p = control)
                {
                    Sqff.WriteHeader(p, Sqff.MsgHeartbeat, consoleIdx, flags, 0, 0, 0, seq, 0, 0);
                }
                return Send(control, Sqff.HeaderSize);
            }
        }

        void ReaderLoop()
        {
            byte[] header = new byte[Sqff.HeaderSize];
            byte[] scratch = new byte[64 * 1024];
            try
            {
                while (alive)
                {
                    ReadExact(header, Sqff.HeaderSize);
                    if (!Sqff.HasMagic(header) || header[4] != Sqff.Version)
                        throw new InvalidOperationException("bad SQFF header from sidecar");
                    byte type = header[5];
                    uint payload = Sqff.GetU32(header, 24);
                    if (payload > Sqff.MaxInboundPayload)
                        throw new InvalidOperationException("oversized SQFF payload " + payload);
                    while (payload > 0)   // nothing inbound carries a payload we use yet; drain it
                    {
                        int chunk = (int)Math.Min(payload, (uint)scratch.Length);
                        ReadExact(scratch, chunk);
                        payload -= (uint)chunk;
                    }
                    switch (type)
                    {
                        case Sqff.MsgHeartbeat:
                            if (!CaptureSuspended) SendHeartbeat(Sqff.GetU32(header, 20));
                            break;
                        case Sqff.MsgResizeCmd:
                            {
                                uint w = Sqff.GetU32(header, 8);
                                uint h = Sqff.GetU32(header, 12);
                                if (header[6] != consoleIdx)
                                {
                                    Log.Info("resize for console {0} ignored (this is console {1})", header[6], consoleIdx);
                                }
                                else if (!Sqff.IsValidResize(w, h))
                                {
                                    Log.Info("resize {0}x{1} ignored (valid range is 64..{2} per dimension)", w, h, Sqff.MaxDim);
                                }
                                else if (onResize != null)
                                {
                                    onResize((int)w, (int)h);
                                }
                                break;
                            }
                    }
                }
            }
            catch (Exception e)
            {
                if (alive) Log.Info("connection closed: {0}", e.Message);
            }
            finally
            {
                Kill();
            }
        }

        void ReadExact(byte[] buf, int count)
        {
            int off = 0;
            while (off < count)
            {
                int n = socket.Receive(buf, off, count - off, SocketFlags.None);
                if (n <= 0) throw new InvalidOperationException("peer closed the connection");
                off += n;
            }
        }

        void Kill()
        {
            alive = false;
            try
            {
                socket.Shutdown(SocketShutdown.Both);
            }
            catch (Exception)
            {
            }
            try
            {
                socket.Close();
            }
            catch (Exception)
            {
            }
        }

        public void Dispose()
        {
            Kill();
            if (Thread.CurrentThread != reader) reader.Join(2000);
        }
    }

    // =============================================================================================
    // Frame pacing (high-resolution waitable timer + 1 ms system timer resolution)
    // =============================================================================================
    internal sealed class TimerResolution : IDisposable
    {
        readonly uint periodMs;
        bool active;

        public TimerResolution(uint periodMs)
        {
            this.periodMs = periodMs;
            if (Native.IsWindows && periodMs > 0)
            {
                try
                {
                    active = Native.timeBeginPeriod(periodMs) == 0;
                }
                catch
                {
                    active = false;
                }
            }
        }

        public void Dispose()
        {
            if (active)
            {
                active = false;
                try
                {
                    Native.timeEndPeriod(periodMs);
                }
                catch
                {
                }
            }
        }
    }

    internal sealed class Pacer : IDisposable
    {
        IntPtr timer;

        public Pacer()
        {
            timer = Native.CreateWaitableTimerExW(IntPtr.Zero, null, Native.CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                Native.TIMER_ALL_ACCESS);
            if (timer == IntPtr.Zero)   // pre-1803 Windows: regular waitable timer
                timer = Native.CreateWaitableTimerExW(IntPtr.Zero, null, 0, Native.TIMER_ALL_ACCESS);
        }

        public void WaitUntil(long dueTicks)
        {
            long remaining = dueTicks - Stopwatch.GetTimestamp();
            if (remaining <= 0) return;
            long hundredNs = remaining * 10000000L / Stopwatch.Frequency;
            if (hundredNs < 2000) return;   // < 0.2 ms: not worth a wait; AcquireNextFrame blocks anyway
            if (timer != IntPtr.Zero)
            {
                long due = -hundredNs;   // negative = relative
                if (Native.SetWaitableTimer(timer, ref due, 0, IntPtr.Zero, IntPtr.Zero, false))
                {
                    Native.WaitForSingleObject(timer, 1000);
                    return;
                }
            }
            Thread.Sleep((int)Math.Max(1, hundredNs / 10000));
        }

        public void Dispose()
        {
            if (timer != IntPtr.Zero)
            {
                Native.CloseHandle(timer);
                timer = IntPtr.Zero;
            }
        }
    }

    // =============================================================================================
    // Statistics
    // =============================================================================================
    internal sealed class Stats
    {
        long windowStart = Stopwatch.GetTimestamp();
        long frames, keyframes, rawFrames, bytes, dirtyPixels, screenPixels, tiles, encodeTicks;

        public void Add(CapturedFrame f, int messageBytes, FrameEncoder enc)
        {
            frames++;
            if (f.Full) keyframes++;
            if (enc.LastMsgType == Sqff.MsgFrameRawBgra || (enc.LastFlags & Sqff.FlagRawTiles) != 0) rawFrames++;
            bytes += messageBytes;
            dirtyPixels += f.DirtyPixels;
            screenPixels += (long)f.Width * f.Height;
            tiles += f.TileCount;
            encodeTicks += enc.LastEncodeTicks;
        }

        public void AddSqsh(CapturedFrame f, SqshPublisher publisher)
        {
            frames++;
            if (f.Full) keyframes++;
            bytes += publisher.LastCopiedBytes;
            dirtyPixels += f.DirtyPixels;
            screenPixels += (long)f.Width * f.Height;
            encodeTicks += publisher.LastCopyTicks;
        }

        public void MaybePrintSqsh(int intervalSec, Duplicator d, SqshPublisher publisher)
        {
            if (intervalSec <= 0) return;
            long now = Stopwatch.GetTimestamp();
            double secs = (double)(now - windowStart) / Stopwatch.Frequency;
            if (secs < intervalSec) return;
            double tickMs = 1000.0 / Stopwatch.Frequency;
            string mode = publisher != null && publisher.UsingV2
                ? string.Format("v2 gen={0} drop={1} busy={2}",
                    publisher.Generation, publisher.DroppedReadySlots, publisher.SlotBusySkips)
                : "v1";
            Log.Info("ivshmem stats: {0:F1} fps | sqsh {1} | dirty {2:F1}% | {3:F1} MB/s copied | " +
                     "avg copy {4:F3} ms/frame | {5} key | {6} {7}x{8}",
                frames / secs,
                mode,
                screenPixels > 0 ? 100.0 * dirtyPixels / screenPixels : 0.0,
                bytes / secs / 1e6,
                frames > 0 ? encodeTicks * tickMs / frames : 0.0,
                keyframes, d.DeviceName ?? "-", d.Width, d.Height);
            windowStart = now;
            frames = keyframes = rawFrames = bytes = dirtyPixels = screenPixels = tiles = encodeTicks = 0;
        }

        public void MaybePrint(int intervalSec, Duplicator d)
        {
            if (intervalSec <= 0) return;
            long now = Stopwatch.GetTimestamp();
            double secs = (double)(now - windowStart) / Stopwatch.Frequency;
            if (secs < intervalSec) return;
            double tickMs = 1000.0 / Stopwatch.Frequency;
            Log.Info("stats: {0:F1} fps | dirty {1:F1}% | {2:F1} Mbps | {3} key / {4} raw | tiles/frame {5:F1} | " +
                     "avg tile {6:F3} ms | encode {7:F2} ms/frame | {8} {9}x{10}",
                frames / secs,
                screenPixels > 0 ? 100.0 * dirtyPixels / screenPixels : 0.0,
                bytes * 8.0 / secs / 1e6,
                keyframes, rawFrames,
                frames > 0 ? (double)tiles / frames : 0.0,
                tiles > 0 ? encodeTicks * tickMs / tiles : 0.0,
                frames > 0 ? encodeTicks * tickMs / frames : 0.0,
                d.DeviceName ?? "-", d.Width, d.Height);
            windowStart = now;
            frames = keyframes = rawFrames = bytes = dirtyPixels = screenPixels = tiles = encodeTicks = 0;
        }
    }

    // =============================================================================================
    // Capture daemon
    // =============================================================================================
    internal sealed unsafe class CaptureDaemon
    {
        const uint AcquireTimeoutMs = 100;
        const int KeyframeTimeoutsBeforeReset = 10;   // ~1 s without a first frame -> recreate duplication

        readonly Options opts;
        readonly Duplicator dup = new Duplicator();
        readonly CapturedFrame frame = new CapturedFrame();
        readonly FrameEncoder encoder;
        readonly Stats stats = new Stats();
        volatile bool stop;
        volatile Session session;
        bool accessLostRecovery;
        uint seq;
        int oversizeWarnings;
        string sticky;

        public CaptureDaemon(Options opts)
        {
            this.opts = opts;
            encoder = opts.Ivshmem ? null : new FrameEncoder(opts.Lz4, (byte)opts.ConsoleIdx);
        }

        void SuspendForAccessLost(Session s)
        {
            bool announce = !accessLostRecovery;
            accessLostRecovery = true;
            if (s == null) return;
            s.CaptureSuspended = true;
            if (announce) s.SendHeartbeat(0, Sqff.FlagRelease);
        }

        void ResumeAfterAccessLost(Session s)
        {
            if (!accessLostRecovery) return;
            accessLostRecovery = false;
            if (s != null) s.CaptureSuspended = false;
        }

        void RestoreSuspendedSession(Session s)
        {
            if (!accessLostRecovery || s == null) return;
            s.CaptureSuspended = true;
            s.SendHeartbeat(0, Sqff.FlagRelease);
        }

        public int Run()
        {
            Console.CancelKeyPress += OnCancel;
            Thread.CurrentThread.Priority = ThreadPriority.AboveNormal;
            GCSettings.LatencyMode = GCLatencyMode.SustainedLowLatency;
            using (new TimerResolution(1))
            {
                if (opts.Ivshmem) return RunIvshmem();
                Log.Info("SelkiesWinCapture: target {0} fps, {1}, output={2}, console={3}, sidecar {4}:{5}",
                    opts.Fps, opts.Lz4 ? "lz4 dirty tiles" : "raw", opts.Output, opts.ConsoleIdx, opts.Host, opts.Port);

                using (Pacer pacer = new Pacer())
                {
                    int failures = 0;
                    while (!stop)
                    {
                        string err;
                        Session s = Session.Connect(opts, HandleResize, out err);
                        if (s == null)
                        {
                            if (failures++ % 20 == 0) Log.Info("connect {0}:{1} failed ({2}); retrying every 500 ms",
                                opts.Host, opts.Port, err);
                            Thread.Sleep(500);
                            continue;
                        }
                        failures = 0;
                        Log.Info("connected to sidecar {0}:{1}", opts.Host, opts.Port);
                        session = s;
                        try
                        {
                            RunSession(s, pacer);
                        }
                        finally
                        {
                            session = null;
                            s.Dispose();
                        }
                        if (!stop)
                        {
                            Log.Info("disconnected; reconnecting in 500 ms");
                            Thread.Sleep(500);
                        }
                    }
                }
                dup.Dispose();
                frame.Dispose();
                encoder.Dispose();
                return 0;
            }
        }

        int RunIvshmem()
        {
            try
            {
                SharedMemoryMapping mapping;
                try
                {
                    mapping = SharedMemoryMapping.Open(opts);
                }
                catch (Exception e)
                {
                    Log.Info("ivshmem init failed: {0}", e.Message);
                    return 1;
                }
                using (mapping)
                using (SqshPublisher publisher = new SqshPublisher(mapping.Base, mapping.Size, (uint)opts.ConsoleIdx))
                using (Pacer pacer = new Pacer())
                {
                    dup.ShmPublisher = publisher;
                    Log.Info("SelkiesWinCapture: target {0} fps, SQSH ivshmem, output={1}, console={2}, " +
                             "shared memory {3:F1} MiB ({4}), control={5}",
                        opts.Fps, opts.Output, opts.ConsoleIdx, mapping.Size / 1048576.0, mapping.Description,
                        opts.HostSpecified ? "TCP resize/heartbeat only" : "disabled (no TCP socket)");
                    if (mapping.PeerId >= 0) Log.Info("ivshmem peer id {0}", mapping.PeerId);

                    long freq = Stopwatch.Frequency;
                    double exactPeriod = (double)freq / opts.Fps;
                    double nextDue = 0.0;
                    long nextInit = 0, nextConnect = 0, lastPublish = 0;
                    int initFailures = 0, keyTimeouts = 0, controlFailures = 0;
                    bool keyframePending = true;
                    Session control = null;
                    try
                    {
                        while (!stop)
                        {
                            long now = Stopwatch.GetTimestamp();
                            if (opts.HostSpecified)
                            {
                                if (control != null && !control.Alive)
                                {
                                    control.Dispose();
                                    control = null;
                                    session = null;
                                    nextConnect = now + freq / 2;
                                }
                                if (control == null && now >= nextConnect)
                                {
                                    string err;
                                    control = Session.Connect(opts, HandleResize, out err);
                                    if (control == null)
                                    {
                                        if (controlFailures++ % 20 == 0)
                                            Log.Info("control connect failed ({0}); capture continues over ivshmem", err);
                                        nextConnect = Stopwatch.GetTimestamp() + freq / 2;
                                    }
                                    else
                                    {
                                        controlFailures = 0;
                                        session = control;
                                        RestoreSuspendedSession(control);
                                        Log.Info("connected SQSH control channel (no pixel traffic)");
                                    }
                                }
                                if (!accessLostRecovery && control != null && now - control.LastSendTicks > freq)
                                    control.SendHeartbeat(0);
                            }

                            if (!dup.IsReady)
                            {
                                if (now < nextInit)
                                {
                                    Thread.Sleep(20);
                                    continue;
                                }
                                string msg;
                                int hr = dup.Init(opts, sticky, out msg);
                                if (hr < 0)
                                {
                                    if (initFailures++ % 10 == 0) Log.Info("capture init failed: {0}; retrying", msg);
                                    nextInit = Stopwatch.GetTimestamp() + Math.Min(2000, 100 * initFailures) * freq / 1000;
                                    continue;
                                }
                                initFailures = 0;
                                sticky = dup.DeviceName;
                                keyframePending = true;
                                keyTimeouts = 0;
                                nextDue = 0.0;
                                Log.Info("{0}", msg);
                            }

                            // When the output refresh rate is at or below opts.Fps (e.g. 120 Hz @ --fps 120),
                            // let DXGI AcquireNextFrame pace capture directly with zero pre-acquire timer ratchet.
                            // When down-pacing below display Hz, use an absolute phase-locked deadline anchored
                            // to AcquireNextFrame completion (never post-publish copy completion).
                            bool sourceDriven = dup.RefreshHz > 0 && dup.RefreshHz <= opts.Fps;
                            if (!sourceDriven && nextDue > 0.0)
                                pacer.WaitUntil((long)nextDue);
                            CaptureStatus st = dup.Capture(AcquireTimeoutMs, keyframePending, frame);
                            long afterCapture = Stopwatch.GetTimestamp();

                            if ((st == CaptureStatus.Timeout || st == CaptureStatus.NoChange) &&
                                !keyframePending && afterCapture - lastPublish >= freq)
                            {
                                publisher.Keepalive();
                                lastPublish = afterCapture;
                                stats.MaybePrintSqsh(opts.StatsInterval, dup, publisher);
                            }

                            if (st == CaptureStatus.Timeout)
                            {
                                nextDue = 0.0;
                                if (!keyframePending) continue;
                                if (!dup.CaptureFromStaging(frame))
                                {
                                    if (++keyTimeouts >= KeyframeTimeoutsBeforeReset)
                                    {
                                        Log.Info("no initial frame from duplication; recreating");
                                        dup.Reset();
                                        keyTimeouts = 0;
                                    }
                                    continue;
                                }
                            }
                            else if (st == CaptureStatus.NoChange)
                            {
                                nextDue = 0.0;
                                continue;
                            }
                            else if (st == CaptureStatus.Lost)
                            {
                                Log.Info("duplication lost ({0}: {1}); recreating + keyframe",
                                    dup.LastOp, HResults.Name(dup.LastHr));
                                if (dup.LastHr == HResults.DXGI_ERROR_ACCESS_LOST) SuspendForAccessLost(control);
                                dup.Reset();
                                keyframePending = true;
                                nextDue = 0.0;
                                nextInit = afterCapture + freq * 30 / 1000;
                                continue;
                            }

                            keyframePending = false;
                            ResumeAfterAccessLost(control);
                            keyTimeouts = 0;
                            lastPublish = afterCapture;
                            stats.AddSqsh(frame, publisher);
                            stats.MaybePrintSqsh(opts.StatsInterval, dup, publisher);
                            if (sourceDriven)
                            {
                                nextDue = 0.0;
                            }
                            else
                            {
                                long anchor = dup.LastAcquireTicks > 0 ? dup.LastAcquireTicks : afterCapture;
                                if (nextDue <= 0.0 || afterCapture - nextDue > exactPeriod * 2.0)
                                    nextDue = anchor + exactPeriod;
                                else
                                    nextDue += exactPeriod;
                            }
                        }
                        return 0;
                    }
                    catch (InvalidOperationException e)
                    {
                        Log.Info("ivshmem publishing stopped: {0}", e.Message);
                        return 1;
                    }
                    finally
                    {
                        dup.ShmPublisher = null;
                        session = null;
                        if (control != null) control.Dispose();
                    }
                }
            }
            finally
            {
                dup.Dispose();
                frame.Dispose();
                if (encoder != null) encoder.Dispose();
            }
        }

        void OnCancel(object sender, ConsoleCancelEventArgs e)
        {
            e.Cancel = true;
            stop = true;
            Session s = session;
            if (s != null) s.Dispose();
        }

        void HandleResize(int width, int height)
        {
            string device = dup.DeviceName;
            if (device == null)
            {
                Log.Info("resize {0}x{1} ignored: no output captured yet", width, height);
                return;
            }
            Log.Info("resize request {0}x{1} for {2}", width, height, device);
            Displays.ApplyResize(device, width, height, opts.Fps);
            // The mode change surfaces as DXGI_ERROR_ACCESS_LOST -> duplication recreate -> keyframe.
        }

        void RunSession(Session s, Pacer pacer)
        {
            RestoreSuspendedSession(s);
            long freq = Stopwatch.Frequency;
            double exactPeriod = (double)freq / opts.Fps;
            long heartbeatEvery = freq;                                // 1 s idle heartbeat
            double nextDue = 0.0;
            long nextInit = 0;
            int initFailures = 0;
            int keyTimeouts = 0;
            bool keyframePending = true;

            while (!stop && s.Alive)
            {
                long now = Stopwatch.GetTimestamp();
                if (!accessLostRecovery && now - s.LastSendTicks > heartbeatEvery) s.SendHeartbeat(0);

                if (!dup.IsReady)
                {
                    if (now < nextInit)
                    {
                        Thread.Sleep(20);
                        continue;
                    }
                    string msg;
                    int hr = dup.Init(opts, sticky, out msg);
                    if (hr < 0)
                    {
                        if (initFailures++ % 10 == 0) Log.Info("capture init failed: {0}; retrying", msg);
                        nextInit = Stopwatch.GetTimestamp() + Math.Min(2000, 100 * initFailures) * freq / 1000;
                        continue;
                    }
                    initFailures = 0;
                    sticky = dup.DeviceName;
                    keyframePending = true;
                    keyTimeouts = 0;
                    nextDue = 0.0;
                    Log.Info("{0}", msg);
                }

                bool sourceDriven = dup.RefreshHz > 0 && dup.RefreshHz <= opts.Fps;
                if (!sourceDriven && nextDue > 0.0)
                    pacer.WaitUntil((long)nextDue);
                CaptureStatus st = dup.Capture(AcquireTimeoutMs, keyframePending, frame);
                long afterCapture = Stopwatch.GetTimestamp();

                if (st == CaptureStatus.Timeout)
                {
                    nextDue = 0.0;
                    if (!keyframePending) continue;
                    if (!dup.CaptureFromStaging(frame))
                    {
                        if (++keyTimeouts >= KeyframeTimeoutsBeforeReset)
                        {
                            Log.Info("no initial frame from duplication; recreating");
                            dup.Reset();
                            keyTimeouts = 0;
                        }
                        continue;
                    }
                }
                else if (st == CaptureStatus.NoChange)
                {
                    nextDue = 0.0;
                    continue;
                }
                else if (st == CaptureStatus.Lost)
                {
                    Log.Info("duplication lost ({0}: {1}); recreating + keyframe", dup.LastOp, HResults.Name(dup.LastHr));
                    if (dup.LastHr == HResults.DXGI_ERROR_ACCESS_LOST) SuspendForAccessLost(s);
                    dup.Reset();
                    keyframePending = true;
                    nextDue = 0.0;
                    nextInit = afterCapture + freq * 30 / 1000;   // let a mode switch settle for 30 ms
                    continue;
                }

                if (frame.Width > Sqff.MaxDim || frame.Height > Sqff.MaxDim)
                {
                    if (oversizeWarnings++ % 100 == 0)
                        Log.Info("frame {0}x{1} exceeds the sidecar limit {2}x{2}; not sent (lower the resolution)",
                            frame.Width, frame.Height, Sqff.MaxDim);
                    keyframePending = true;
                    continue;
                }
                int len = encoder.Encode(frame, seq);
                if (len - Sqff.HeaderSize > Sqff.MaxFramePayload)
                {
                    if (oversizeWarnings++ % 100 == 0)
                        Log.Info("frame message of {0} bytes exceeds the sidecar 64 MiB cap; dropped{1}",
                            len, opts.Lz4 ? "" : " (use --lz4)");
                    keyframePending = true;   // the next frame re-syncs the whole screen
                    continue;
                }
                seq++;
                if (!s.Send(encoder.Buffer, len)) break;
                ResumeAfterAccessLost(s);
                keyframePending = false;
                keyTimeouts = 0;
                stats.Add(frame, len, encoder);
                stats.MaybePrint(opts.StatsInterval, dup);
                if (sourceDriven)
                {
                    nextDue = 0.0;
                }
                else
                {
                    long anchor = dup.LastAcquireTicks > 0 ? dup.LastAcquireTicks : afterCapture;
                    if (nextDue <= 0.0 || afterCapture - nextDue > exactPeriod * 2.0)
                        nextDue = anchor + exactPeriod;
                    else
                        nextDue += exactPeriod;
                }
            }
        }
    }

    // =============================================================================================
    // Non-destructive preflight diagnostics
    // =============================================================================================
    internal static class Preflight
    {
        static int failures;

        public static int Run(Options o)
        {
            failures = 0;
            Log.Info("PRE-FLIGHT SelkiesWinCapture 1.2.0");
            bool windows = Native.IsWindows;
            Report(windows, "OS: " + Environment.OSVersion.VersionString);
            Report(IntPtr.Size == 8, "64-bit process: " + (IntPtr.Size == 8 ? "yes" : "no"));
            Report(Environment.Is64BitOperatingSystem, "64-bit OS: " +
                (Environment.Is64BitOperatingSystem ? "yes" : "no"));

            if (windows) CheckSession();
            else Log.Info("[INFO] Session: Windows session diagnostics unavailable");

            if (windows) CheckDxgi();
            else Report(false, "DXGI: requires Windows");

            CheckIvshmem(o, windows);
            if (o.HostSpecified || !o.Ivshmem) CheckTcp(o.Host, o.Port);
            else Log.Info("[INFO] FastFrame TCP: skipped (standalone --ivshmem; pass --host to probe)");

            Log.Info(failures == 0 ? "PRE-FLIGHT PASS" : "PRE-FLIGHT FAIL (" + failures + " critical checks failed)");
            return failures == 0 ? 0 : 1;
        }

        static void Report(bool ok, string message)
        {
            Log.Info("{0}{1}", ok ? "[OK] " : "[FAIL] ", message);
            if (!ok) failures++;
        }

        static void CheckSession()
        {
            try
            {
                uint sessionId;
                using (Process current = Process.GetCurrentProcess())
                {
                    if (!Native.ProcessIdToSessionId((uint)current.Id, out sessionId))
                    {
                        Report(false, "Session: ProcessIdToSessionId failed (Win32 error " +
                            Marshal.GetLastWin32Error() + ")");
                        return;
                    }
                }
                if (sessionId == 0)
                    Log.Info("[WARN] Session ID: 0; DXGI Desktop Duplication requires an interactive session");
                else
                    Report(true, "Session ID: " + sessionId + " (interactive)");
            }
            catch (Exception e)
            {
                Report(false, "Session: " + e.Message);
            }
        }

        static void CheckDxgi()
        {
            try
            {
                List<OutputInfo> outputs;
                List<string> adapters;
                int hr = Displays.Enumerate(out outputs, out adapters);
                if (hr < 0)
                {
                    Report(false, "DXGI enumeration: " + HResults.Name(hr));
                    return;
                }
                for (int i = 0; i < adapters.Count; i++) Log.Info("[INFO] adapter {0}: {1}", i, adapters[i]);
                foreach (OutputInfo output in outputs) Log.Info("[INFO] output {0}", output);
                string why;
                OutputInfo selected = Displays.Select(outputs, "auto", null, out why);
                if (selected == null) Report(false, "--output auto: " + why);
                else Report(selected.Attached, "--output auto: " + selected);
            }
            catch (Exception e)
            {
                Report(false, "DXGI enumeration: " + e.Message);
            }
        }

        static void CheckIvshmem(Options o, bool windows)
        {
            if (!windows)
            {
                if (o.Ivshmem) Report(false, "ivshmem: requires Windows");
                else Log.Info("[INFO] ivshmem: skipped (not Windows)");
                return;
            }
            ulong size;
            string error;
            if (!SharedMemoryMapping.TryGetDeviceSize(out size, out error))
            {
                if (o.Ivshmem) Report(false, "ivshmem: " + error);
                else Log.Info("[INFO] ivshmem: unavailable (optional): {0}", error);
                return;
            }
            Log.Info("[OK] ivshmem: Red Hat device present, BAR {0} MiB ({1} bytes)",
                ((double)size / (1024.0 * 1024.0)).ToString("F1"), size);
            if (o.Ivshmem && size < SqshPublisher.HeaderLength)
                Report(false, "ivshmem BAR is too small for the SQSH header");
        }

        static void CheckTcp(string host, int port)
        {
            TcpClient client = null;
            try
            {
                IPAddress literal;
                bool v6 = IPAddress.TryParse(host, out literal) && literal.AddressFamily == AddressFamily.InterNetworkV6;
                client = new TcpClient(v6 ? AddressFamily.InterNetworkV6 : AddressFamily.InterNetwork);
                IAsyncResult async = client.BeginConnect(host, port, null, null);
                using (WaitHandle wait = async.AsyncWaitHandle)
                {
                    if (!wait.WaitOne(1500))
                    {
                        Report(false, "FastFrame TCP " + host + ":" + port + ": unreachable (1500 ms timeout)");
                        return;
                    }
                }
                client.EndConnect(async);
                Report(true, "FastFrame TCP " + host + ":" + port + ": reachable (probe sent no data)");
            }
            catch (Exception e)
            {
                Report(false, "FastFrame TCP " + host + ":" + port + ": unreachable (" + e.Message + ")");
            }
            finally
            {
                if (client != null) client.Close();
            }
        }
    }

    // =============================================================================================
    // Self test
    // =============================================================================================
    internal static unsafe class SelfTest
    {
        static int failures;

        static void Check(bool ok, string what)
        {
            if (!ok)
            {
                failures++;
                Console.WriteLine("  FAIL " + what);
            }
        }

        public static int Run(Options o)
        {
            failures = 0;
            Console.WriteLine("[1/10] SQFF header encoding");
            TestHeader();
            Console.WriteLine("[2/10] x64 struct layouts");
            TestLayouts();
            Console.WriteLine("[3/10] LZ4 known vectors + round trips");
            TestLz4();
            Console.WriteLine("[4/10] dirty rect normalization");
            TestRects();
            Console.WriteLine("[5/10] SQFF frame messages (lz4 / raw / fallback)");
            TestFrameMessages();
            Console.WriteLine("[6/10] DXGI outputs");
            if (Native.IsWindows) TestDxgi(o);
            else Console.WriteLine("  skipped (not Windows)");
            Console.WriteLine("[7/10] SQSH ivshmem header layout, double-buffer slot alignment, and dirty-rect publish");
            TestSqsh();
            Console.WriteLine("[8/10] ResizeCmd bounds");
            TestResizeBounds();
            Console.WriteLine("[9/10] command-line options");
            TestOptions();
            Console.WriteLine("[10/10] rotating log file");
            TestLogRotation();

            Console.WriteLine(failures == 0 ? "SELF-TEST PASS" : "SELF-TEST FAIL (" + failures + " failures)");
            return failures == 0 ? 0 : 1;
        }

        static void TestHeader()
        {
            byte[] h = new byte[32];
            fixed (byte* p = h)
            {
                Sqff.WriteHeader(p, Sqff.MsgFrameLz4Tiles, 1, Sqff.FlagKeyframe, 1920, 1080, 7680, 0x01020304,
                    0xAABBCCDD, 3);
            }
            byte[] expect =
            {
                0x53, 0x51, 0x46, 0x46, 0x01, 0x02, 0x01, 0x01,
                0x80, 0x07, 0x00, 0x00, 0x38, 0x04, 0x00, 0x00,
                0x00, 0x1E, 0x00, 0x00, 0x04, 0x03, 0x02, 0x01,
                0xDD, 0xCC, 0xBB, 0xAA, 0x03, 0x00, 0x00, 0x00
            };
            Check(Equal(h, expect, 32), "header bytes " + Hex(h, 32));
            fixed (byte* p = h)
            {
                Sqff.WriteHeader(p, Sqff.MsgHeartbeat, 0, 0, 0, 0, 0, 0, 0, 0);
            }
            Check(h[5] == 8 && Sqff.GetU32(h, 24) == 0 && Sqff.HasMagic(h), "heartbeat header");
            fixed (byte* p = h)
            {
                Sqff.WriteHeader(p, Sqff.MsgHeartbeat, 0, Sqff.FlagRelease, 0, 0, 0, 0, 0, 0);
            }
            Check(h[7] == 0x80, "heartbeat explicit-release flag");
            Check(Sqff.MsgResizeCmd == 7 && Sqff.MsgFrameRawBgra == 1 && Sqff.MsgAudioInPcm48k == 6, "msg type ids");
        }

        static void TestResizeBounds()
        {
            Check(Sqff.MaxDim == 8192, "resize maximum matches SQSH and the sidecar");
            Check(Sqff.IsValidResize(1920, 1080), "accept 1920x1080");
            Check(Sqff.IsValidResize(8192, 8192), "accept 8192x8192");
            Check(!Sqff.IsValidResize(16384, 8640), "reject 16384x8640");
            Check(!Sqff.IsValidResize(8193, 1080), "reject width above 8192");
            Check(!Sqff.IsValidResize(0, 1080), "reject 0x1080");
            Check(!Sqff.IsValidResize(63, 64), "reject dimensions below 64");
        }

        static void TestOptions()
        {
            Options parsed;
            string error;
            bool ok = Options.TryParse(new[] { "--version" }, out parsed, out error);
            Check(ok && parsed.Version && !parsed.Check, "parse --version: " + error);

            string logPath = Path.Combine("logs", "capture.log");
            ok = Options.TryParse(new[]
            {
                "--check", "--log-file", logPath, "--ivshmem", "--shm-file=shared.bin",
                "--host", "sidecar.example.invalid", "--port", "20000"
            }, out parsed, out error);
            Check(ok && parsed.Check && parsed.LogFile == logPath && parsed.Ivshmem &&
                parsed.ShmFile == "shared.bin" && parsed.Host == "sidecar.example.invalid" &&
                parsed.HostSpecified && parsed.Port == 20000, "parse diagnostics and endpoint options: " + error);

            ok = Options.TryParse(new[] { "--log-file" }, out parsed, out error);
            Check(!ok && error != null, "--log-file requires a value");
            ok = Options.TryParse(new[] { "--shm-file", "shared.bin" }, out parsed, out error);
            Check(!ok && error != null, "--shm-file still requires --ivshmem");
        }

        static void TestLogRotation()
        {
            string tempRoot = Path.Combine(Path.GetTempPath(), "SelkiesWinCapture-" + Guid.NewGuid().ToString("N"));
            string logPath = Path.Combine(tempRoot, "nested", "capture.log");
            try
            {
                using (LogWriter writer = new LogWriter(logPath, 256, 2))
                {
                    for (int i = 0; i < 18; i++) writer.WriteLine("rotation-entry-" + i.ToString("00"));
                }
                Check(File.Exists(logPath) && File.Exists(logPath + ".1") && File.Exists(logPath + ".2"),
                    "active log and two backups exist");
                Check(!File.Exists(logPath + ".3"), "old backups are deleted");
                string active = File.ReadAllText(logPath);
                string first = File.ReadAllText(logPath + ".1");
                string second = File.ReadAllText(logPath + ".2");
                Check(active.Contains("rotation-entry-17") && !active.Contains("rotation-entry-14"),
                    "active log contains newest entries");
                Check(first.Contains("rotation-entry-10") && first.Contains("rotation-entry-14"),
                    ".1 contains the previous generation");
                Check(second.Contains("rotation-entry-05") && second.Contains("rotation-entry-09"),
                    ".2 contains the older generation");
                Check(new FileInfo(logPath).Length <= 256 && new FileInfo(logPath + ".1").Length <= 256 &&
                    new FileInfo(logPath + ".2").Length <= 256, "all rotated files are size-bounded");
                Check(active.StartsWith("[", StringComparison.Ordinal) && active.Length > 27 &&
                    active[25] == ' ' && active.Contains("] rotation-entry-"),
                    "log lines include full timestamps");
            }
            catch (Exception e)
            {
                Check(false, "rotating log exception: " + e.Message);
            }
            finally
            {
                try
                {
                    if (Directory.Exists(tempRoot)) Directory.Delete(tempRoot, true);
                }
                catch (Exception e)
                {
                    Check(false, "temporary log cleanup: " + e.Message);
                }
            }
            Check(!Directory.Exists(tempRoot), "temporary log directory removed");
        }

        static void Layout(Type t, int size, string[] fields, int[] offsets)
        {
            int actual = Marshal.SizeOf(t);
            Check(actual == size, t.Name + " size " + actual + " != " + size);
            for (int i = 0; i < fields.Length; i++)
            {
                int off = Marshal.OffsetOf(t, fields[i]).ToInt32();
                Check(off == offsets[i], t.Name + "." + fields[i] + " @" + off + " != " + offsets[i]);
            }
        }

        static void TestLayouts()
        {
            Check(IntPtr.Size == 8, "process must be 64-bit (IntPtr.Size=" + IntPtr.Size + ")");
            Layout(typeof(RECT), 16, new[] { "Left", "Top", "Right", "Bottom" }, new[] { 0, 4, 8, 12 });
            Layout(typeof(DXGI_OUTDUPL_MOVE_RECT), 24, new[] { "SourceX", "DestLeft", "DestBottom" }, new[] { 0, 8, 20 });
            Layout(typeof(DXGI_OUTDUPL_FRAME_INFO), 48,
                new[] { "LastPresentTime", "AccumulatedFrames", "PointerX", "PointerVisible", "TotalMetadataBufferSize", "PointerShapeBufferSize" },
                new[] { 0, 16, 28, 36, 40, 44 });
            Layout(typeof(DXGI_OUTDUPL_DESC), 36, new[] { "Format", "Rotation", "DesktopImageInSystemMemory" }, new[] { 16, 28, 32 });
            Layout(typeof(DXGI_OUTPUT_DESC), 96, new[] { "DeviceName", "Left", "AttachedToDesktop", "Rotation", "Monitor" },
                new[] { 0, 64, 80, 84, 88 });
            Layout(typeof(DXGI_ADAPTER_DESC1), 312, new[] { "VendorId", "DedicatedVideoMemory", "AdapterLuidLow", "Flags" },
                new[] { 256, 272, 296, 304 });
            Layout(typeof(D3D11_TEXTURE2D_DESC), 44, new[] { "Format", "SampleCount", "Usage", "CPUAccessFlags", "MiscFlags" },
                new[] { 16, 20, 28, 36, 40 });
            Layout(typeof(D3D11_MAPPED_SUBRESOURCE), 16, new[] { "pData", "RowPitch", "DepthPitch" }, new[] { 0, 8, 12 });
            Layout(typeof(D3D11_BOX), 24, new[] { "Left", "Front", "Right", "Back" }, new[] { 0, 8, 12, 20 });
            Layout(typeof(DEVMODEW), 220,
                new[] { "dmSize", "dmFields", "dmFormName", "dmBitsPerPel", "dmPelsWidth", "dmPelsHeight", "dmDisplayFrequency", "dmPanningHeight" },
                new[] { 68, 72, 102, 168, 172, 176, 184, 216 });
            Layout(typeof(DISPLAY_DEVICEW), 840, new[] { "DeviceName", "DeviceString", "StateFlags", "DeviceID", "DeviceKey" },
                new[] { 4, 68, 324, 328, 584 });
            Check(sizeof(DEVMODEW) == 220 && sizeof(DISPLAY_DEVICEW) == 840 && sizeof(DXGI_OUTDUPL_FRAME_INFO) == 48,
                "unsafe sizeof() agrees with Marshal.SizeOf");
        }

        static void TestLz4()
        {
            Lz4Encoder enc = new Lz4Encoder();
            // Known vectors: identical to the reference liblz4 LZ4_compress_default() output.
            KnownVector(enc, new byte[32], "1f00010007500000000000");
            KnownVector(enc, new byte[13], "13000100500000000000");
            KnownVector(enc, Encoding.ASCII.GetBytes("abcabcabcabcabcabc"), "366162630300506263616263");
            KnownVector(enc, new byte[12], "c0000000000000000000000000");
            KnownVector(enc, new byte[0], "00");

            int[] sizes = { 0, 1, 4, 5, 11, 12, 13, 14, 15, 16, 19, 20, 31, 64, 255, 269, 270, 271, 1000, 4096,
                65535, 65536, 65537, 70001, 300000, 1 << 20 };
            int cases = 0;
            ulong rng = 0x9E3779B97F4A7C15UL;
            for (int pattern = 0; pattern < 9; pattern++)
            {
                foreach (int n in sizes)
                {
                    byte[] data = MakePattern(pattern, n, ref rng);
                    RoundTrip(enc, data, "pattern " + pattern + " n=" + n);
                    cases++;
                }
            }
            Console.WriteLine("  " + cases + " round trips");
        }

        static byte[] MakePattern(int pattern, int n, ref ulong rng)
        {
            byte[] d = new byte[n];
            switch (pattern)
            {
                case 0: // zeros -> overlapping offset-1 RLE matches
                    break;
                case 1: // single repeated byte
                    for (int i = 0; i < n; i++) d[i] = 0xAB;
                    break;
                case 2: // period-3 (overlapping match, offset < 4)
                    for (int i = 0; i < n; i++) d[i] = (byte)("xyz"[i % 3]);
                    break;
                case 3: // constant BGRA pixel (offset-4 overlap)
                    for (int i = 0; i < n; i++) d[i] = (byte)(i % 4 == 3 ? 0xFF : 0x30 + i % 4);
                    break;
                case 4: // incompressible
                    for (int i = 0; i < n; i++) d[i] = (byte)Next(ref rng);
                    break;
                case 5: // desktop-like BGRA: gradient + text-ish noise + solid areas
                    for (int i = 0; i < n / 4; i++)
                    {
                        int x = i % 1920, y = i / 1920;
                        byte b = (byte)(x * 255 / 1920), g = (byte)(y & 0xFF), r = 0x40;
                        if ((x / 8 + y / 16) % 7 == 0 && (Next(ref rng) & 3) == 0) { b = g = r = 0; }
                        if (x > 1000) { b = 0xF0; g = 0xF0; r = 0xF0; }
                        d[i * 4] = b; d[i * 4 + 1] = g; d[i * 4 + 2] = r; d[i * 4 + 3] = 0xFF;
                    }
                    for (int i = n & ~3; i < n; i++) d[i] = 0xFF;
                    break;
                case 6: // random blocks interleaved with long runs (long literal + long match lengths)
                    {
                        int i = 0;
                        while (i < n)
                        {
                            int run = (int)(Next(ref rng) % 700) + 1;
                            bool lit = (Next(ref rng) & 1) == 0;
                            byte v = (byte)Next(ref rng);
                            for (int k = 0; k < run && i < n; k++, i++) d[i] = lit ? (byte)Next(ref rng) : v;
                        }
                        break;
                    }
                case 7: // random block repeated at distance 65535/65536 (window edge)
                    for (int i = 0; i < n; i++) d[i] = i < 65536 ? (byte)Next(ref rng) : d[i - ((i & 1) == 0 ? 65535 : 65536)];
                    break;
                default: // text
                    {
                        byte[] t = Encoding.ASCII.GetBytes("The quick brown fox jumps over the lazy dog. selkies-qemu fast frame! ");
                        for (int i = 0; i < n; i++) d[i] = (Next(ref rng) % 97 == 0) ? (byte)'#' : t[i % t.Length];
                        break;
                    }
            }
            return d;
        }

        static ulong Next(ref ulong s)
        {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            return s;
        }

        static void KnownVector(Lz4Encoder enc, byte[] data, string hex)
        {
            byte[] c = new byte[Lz4Encoder.MaxCompressedSize(data.Length)];
            int n;
            fixed (byte* s = data.Length > 0 ? data : new byte[1])
            fixed (byte* d = c)
            {
                n = enc.Compress(s, data.Length, d, c.Length);
            }
            string got = Hex(c, n);
            Check(got == hex, "LZ4 vector len " + data.Length + ": got " + got + " expected " + hex);
            RoundTrip(enc, data, "known vector len " + data.Length);
        }

        static void RoundTrip(Lz4Encoder enc, byte[] data, string what)
        {
            int bound = Lz4Encoder.MaxCompressedSize(data.Length);
            byte[] c = new byte[bound];
            byte[] back = new byte[data.Length + 1];
            int clen, dlen;
            fixed (byte* s = data.Length > 0 ? data : new byte[1])
            fixed (byte* d = c)
            fixed (byte* b = back)
            {
                clen = enc.Compress(s, data.Length, d, bound);
                dlen = Lz4Decoder.Decompress(d, clen, b, data.Length, true);
            }
            Check(clen > 0 && clen <= bound, what + ": compressed size " + clen + " / bound " + bound);
            Check(dlen == data.Length, what + ": decoded " + dlen + " bytes, expected " + data.Length);
            if (dlen == data.Length) Check(Equal(data, back, data.Length), what + ": content mismatch");
        }

        static void TestRects()
        {
            RectList r = new RectList(4);
            r.Add(-10, -10, 20, 20);
            r.Add(50, 50, 50, 60);           // empty
            r.Add(90, 95, 500, 500);         // partially outside
            bool full = RectMerger.Normalize(r, 100, 100);
            Check(!full, "clamp: not full");
            Check(AllInBounds(r, 100, 100), "clamp: bounds");

            r.Clear();
            r.Add(0, 0, 10, 10);
            r.Add(10, 0, 20, 10);           // adjacent -> merged
            RectMerger.Normalize(r, 1000, 1000);
            Check(r.Count == 1 && r.X0[0] == 0 && r.X1[0] == 20 && r.Y1[0] == 10, "adjacent merge");

            r.Clear();
            r.Add(0, 0, 2, 2);
            r.Add(990, 990, 992, 992);      // far apart -> kept separate
            RectMerger.Normalize(r, 1000, 1000);
            Check(r.Count == 2, "far rects stay separate");

            r.Clear();
            r.Add(0, 0, 100, 80);           // 80% of the screen -> full
            r.Add(5, 90, 6, 91);
            full = RectMerger.Normalize(r, 100, 100);
            Check(full && r.Count == 1 && r.X1[0] == 100 && r.Y1[0] == 100, ">75% coalesces to full screen");

            ulong rng = 12345;
            for (int trial = 0; trial < 3; trial++)
            {
                int count = trial == 0 ? 200 : trial == 1 ? 250 : 1000;
                const int W = 640, H = 480;
                RectList rl = new RectList(8);
                bool[] want = new bool[W * H];
                for (int i = 0; i < count; i++)
                {
                    int x = (int)(Next(ref rng) % (W + 40)) - 20, y = (int)(Next(ref rng) % (H + 40)) - 20;
                    int w = (int)(Next(ref rng) % 24) + 1, h = (int)(Next(ref rng) % 12) + 1;
                    rl.Add(x, y, x + w, y + h);
                    for (int yy = Math.Max(0, y); yy < Math.Min(H, y + h); yy++)
                        for (int xx = Math.Max(0, x); xx < Math.Min(W, x + w); xx++)
                            want[yy * W + xx] = true;
                }
                RectMerger.Normalize(rl, W, H);
                Check(rl.Count >= 1 && rl.Count <= RectMerger.MaxRects, "storm " + count + ": " + rl.Count + " rects");
                Check(AllInBounds(rl, W, H), "storm " + count + ": bounds");
                bool covered = true;
                for (int p = 0; p < W * H && covered; p++)
                {
                    if (!want[p]) continue;
                    int px = p % W, py = p / W;
                    bool hit = false;
                    for (int i = 0; i < rl.Count && !hit; i++)
                        hit = px >= rl.X0[i] && px < rl.X1[i] && py >= rl.Y0[i] && py < rl.Y1[i];
                    covered = hit;
                }
                Check(covered, "storm " + count + ": every dirty pixel covered");
            }
        }

        static bool AllInBounds(RectList r, int w, int h)
        {
            for (int i = 0; i < r.Count; i++)
                if (r.X0[i] < 0 || r.Y0[i] < 0 || r.X1[i] > w || r.Y1[i] > h || r.X1[i] <= r.X0[i] || r.Y1[i] <= r.Y0[i])
                    return false;
            return true;
        }

        static void TestFrameMessages()
        {
            const int W = 1280, H = 720;
            byte[] screen = MakePattern(5, W * H * 4, ref seedForFrames);
            using (CapturedFrame f = new CapturedFrame())
            {
                fixed (byte* s = screen)
                {
                    // keyframe, LZ4
                    RectList full = new RectList(1);
                    full.Add(0, 0, W, H);
                    f.BuildTiles(full, W, H, true);
                    f.PackFrom(s, W * 4);
                    using (FrameEncoder e = new FrameEncoder(true, 2))
                    {
                        int len = e.Encode(f, 7);
                        VerifyMessage(e.Buffer, len, screen, W, H, Sqff.MsgFrameLz4Tiles, true, 2, 7, "lz4 keyframe");
                    }

                    // delta, LZ4, several rects
                    RectList d = new RectList(4);
                    d.Add(10, 10, 300, 200);
                    d.Add(900, 500, 1280, 720);
                    d.Add(600, 0, 601, 1);
                    RectMerger.Normalize(d, W, H);
                    f.BuildTiles(d, W, H, false);
                    f.PackFrom(s, W * 4);
                    using (FrameEncoder e = new FrameEncoder(true, 0))
                    {
                        int len = e.Encode(f, 8);
                        VerifyMessage(e.Buffer, len, screen, W, H, Sqff.MsgFrameLz4Tiles, false, 0, 8, "lz4 delta");
                    }

                    // --raw: keyframe -> FrameRawBGRA, delta -> raw tiles
                    f.BuildTiles(full, W, H, true);
                    f.PackFrom(s, W * 4);
                    using (FrameEncoder e = new FrameEncoder(false, 0))
                    {
                        int len = e.Encode(f, 9);
                        VerifyMessage(e.Buffer, len, screen, W, H, Sqff.MsgFrameRawBgra, true, 0, 9, "raw keyframe");
                        f.BuildTiles(d, W, H, false);
                        f.PackFrom(s, W * 4);
                        len = e.Encode(f, 10);
                        VerifyMessage(e.Buffer, len, screen, W, H, Sqff.MsgFrameLz4Tiles, false, 0, 10, "raw tiles");
                    }
                }

                // incompressible keyframe -> automatic FrameRawBGRA fallback
                byte[] noise = MakePattern(4, 256 * 128 * 4, ref seedForFrames);
                fixed (byte* s = noise)
                {
                    RectList full = new RectList(1);
                    full.Add(0, 0, 256, 128);
                    f.BuildTiles(full, 256, 128, true);
                    f.PackFrom(s, 256 * 4);
                    using (FrameEncoder e = new FrameEncoder(true, 0))
                    {
                        int len = e.Encode(f, 11);
                        VerifyMessage(e.Buffer, len, noise, 256, 128, Sqff.MsgFrameRawBgra, true, 0, 11, "incompressible fallback");
                    }
                }
            }
        }

        static ulong seedForFrames = 0xC0FFEEUL;

        /// <summary>Parse an SQFF frame exactly like the sidecar would and compare every pixel.</summary>
        static void VerifyMessage(byte[] m, int len, byte[] screen, int W, int H, byte expectType, bool expectKey,
            byte expectConsole, uint expectSeq, string what)
        {
            Check(len >= 32 && Sqff.HasMagic(m) && m[4] == 1, what + ": magic/version");
            Check(m[5] == expectType, what + ": msg_type " + m[5] + " expected " + expectType);
            Check(m[6] == expectConsole, what + ": console_idx");
            Check(((m[7] & Sqff.FlagKeyframe) != 0) == expectKey, what + ": keyframe flag");
            Check(Sqff.GetU32(m, 8) == W && Sqff.GetU32(m, 12) == H && Sqff.GetU32(m, 16) == W * 4, what + ": geometry");
            Check(Sqff.GetU32(m, 20) == expectSeq, what + ": seq");
            uint payload = Sqff.GetU32(m, 24);
            Check(32 + payload == len, what + ": payload_len");
            uint rects = Sqff.GetU32(m, 28);
            if (m[5] == Sqff.MsgFrameRawBgra)
            {
                Check(rects == 0 && payload == (uint)(W * H * 4), what + ": raw payload size");
                Check(Equal(screen, Slice(m, 32, W * H * 4), W * H * 4), what + ": raw pixels");
                return;
            }
            bool rawTiles = (m[7] & Sqff.FlagRawTiles) != 0;
            int p = 32;
            for (uint t = 0; t < rects; t++)
            {
                int x = (int)Sqff.GetU32(m, p), y = (int)Sqff.GetU32(m, p + 4);
                int w = (int)Sqff.GetU32(m, p + 8), h = (int)Sqff.GetU32(m, p + 12);
                int clen = (int)Sqff.GetU32(m, p + 16);
                p += 20;
                Check(x >= 0 && y >= 0 && w > 0 && h > 0 && x + w <= W && y + h <= H, what + ": tile bounds");
                byte[] px = new byte[w * h * 4];
                if (rawTiles)
                {
                    Check(clen == px.Length, what + ": raw tile length");
                    Array.Copy(m, p, px, 0, px.Length);
                }
                else
                {
                    int got;
                    fixed (byte* src = m)
                    fixed (byte* dst = px)
                    {
                        got = Lz4Decoder.Decompress(src + p, clen, dst, px.Length, true);
                    }
                    Check(got == px.Length, what + ": tile decode size");
                }
                bool ok = true;
                for (int row = 0; row < h && ok; row++)
                    for (int b = 0; b < w * 4 && ok; b++)
                        ok = px[row * w * 4 + b] == screen[((y + row) * W + x) * 4 + b];
                Check(ok, what + ": tile pixels at " + x + "," + y + " " + w + "x" + h);
                p += clen;
            }
            Check(p == len, what + ": tiles consume the whole payload");
        }

        static void TestSqsh()
        {
            Check(SqshPublisher.Magic == 0x48535153 && SqshPublisher.Version == 1 &&
                  SqshPublisher.HeaderLength == 4096 && SqshPublisher.HeaderFieldsLength == 64 &&
                  SqshPublisher.PixmanX8R8G8B8 == 0x20020888, "SQSH v1 constants");
            Check(Guids.GUID_DEVINTERFACE_IVSHMEM == new Guid("df576976-569d-4672-95a0-f57e4ea0b210"),
                "ivshmem device interface GUID");
            Layout(typeof(IVSHMEM_MMAP), 32, new[] { "PeerId", "Size", "Pointer", "Vectors" },
                new[] { 0, 8, 16, 24 });
            Layout(typeof(IVSHMEM_MMAP_CONFIG), 1, new[] { "CacheMode" }, new[] { 0 });
            Layout(typeof(SP_DEVICE_INTERFACE_DATA), 32,
                new[] { "cbSize", "InterfaceClassGuid", "Flags", "Reserved" }, new[] { 0, 4, 20, 24 });
            Check(sizeof(IVSHMEM_MMAP) == 32 && Native.SP_DEVICE_INTERFACE_DETAIL_DATA_W_CB_SIZE == 8,
                "ivshmem x64 sizeof and detail-data cbSize");
            Check(Native.IOCTL_IVSHMEM_REQUEST_PEERID == 0x222000 &&
                  Native.IOCTL_IVSHMEM_REQUEST_SIZE == 0x222004 &&
                  Native.IOCTL_IVSHMEM_REQUEST_MMAP == 0x222008 &&
                  Native.IOCTL_IVSHMEM_RELEASE_MMAP == 0x22200C, "ivshmem IOCTL values");
            Check(Native.IVSHMEM_CACHE_NONCACHED == 0 && Native.IVSHMEM_CACHE_WRITECOMBINED == 2,
                "ivshmem cache modes");

            SqshLayout hd = SqshPublisher.GetLayout(1920, 1080);
            Check(hd.Stride == 7680 && hd.Slot0Offset == 4096 && hd.SlotSize == 8294400 &&
                  hd.Slot1Offset == 8298496 && hd.RequiredBytes == 16592896,
                "1920x1080 slot math: " + hd.SlotSize + " / " + hd.Slot1Offset);
            Check(hd.Slot0Offset % 4096 == 0 && hd.Slot1Offset % 4096 == 0 && hd.SlotSize % 4096 == 0,
                "1920x1080 page alignment");
            SqshLayout hd720 = SqshPublisher.GetLayout(1280, 720);
            Check(hd720.Stride == 5120 && hd720.Slot0Offset == 4096 && hd720.SlotSize == 3686400 &&
                  hd720.Slot1Offset == 3690496 && hd720.RequiredBytes == 7376896,
                "1280x720 slot math: " + hd720.SlotSize + " / " + hd720.Slot1Offset);
            Check(hd720.Slot0Offset % 4096 == 0 && hd720.Slot1Offset % 4096 == 0 && hd720.SlotSize % 4096 == 0,
                "1280x720 page alignment");

            const int W = 8, H = 4, Pitch = 40;
            byte[] shm = new byte[3 * SqshPublisher.HeaderLength];
            byte[] source = new byte[Pitch * H];
            byte[] expected = new byte[W * H * 4];
            for (int y = 0; y < H; y++)
                for (int x = 0; x < W; x++)
                    for (int b = 0; b < 4; b++)
                    {
                        byte value = (byte)(0x10 + x + y * W + b * 0x20);
                        source[y * Pitch + x * 4 + b] = value;
                        expected[(y * W + x) * 4 + b] = value;
                    }
            byte[] exactHeader =
            {
                0x53, 0x51, 0x53, 0x48, 0x01, 0x00, 0x00, 0x00,
                0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x03, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00,
                0x04, 0x00, 0x00, 0x00, 0x20, 0x00, 0x00, 0x00,
                0x88, 0x08, 0x02, 0x20, 0x00, 0x10, 0x00, 0x00,
                0x00, 0x20, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x08, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00
            };

            using (CapturedFrame frame = new CapturedFrame())
            fixed (byte* shmPtr = shm)
            fixed (byte* sourcePtr = source)
            using (SqshPublisher publisher = new SqshPublisher(shmPtr, shm.Length, 3))
            {
                RectList full = new RectList(1);
                full.Add(0, 0, W, H);
                frame.BuildTilesForPublish(full, W, H, true);
                publisher.Publish(frame, sourcePtr, Pitch);
                Check(Equal(shm, exactHeader, SqshPublisher.HeaderFieldsLength),
                    "exact 64-byte SQSH keyframe header " + Hex(shm, SqshPublisher.HeaderFieldsLength));
                Check(PixelsEqual(shm, SqshPublisher.HeaderLength, expected),
                    "keyframe pixels copied from padded DXGI rows");
                Check(publisher.LastCopiedBytes == expected.Length, "keyframe copied-byte statistics");
                Check(AllZero(shm, 2 * SqshPublisher.HeaderLength, expected.Length),
                    "first keyframe reserves inactive slot 1");

                for (int y = 1; y < 3; y++)
                    for (int x = 2; x < 5; x++)
                        for (int b = 0; b < 4; b++)
                        {
                            byte value = (byte)(0x80 + x * 3 + y * 5 + b);
                            source[y * Pitch + x * 4 + b] = value;
                            expected[(y * W + x) * 4 + b] = value;
                        }
                RectList dirty = new RectList(1);
                dirty.Add(2, 1, 5, 3);
                frame.BuildTilesForPublish(dirty, W, H, false);
                publisher.Publish(frame, sourcePtr, Pitch);
                Check(Sqff.GetU32(shm, 8) == 2 && Sqff.GetU32(shm, 12) == 0,
                    "delta publishes monotonic seq and keeps active slot steady");
                Check(Sqff.GetU32(shm, 48) == 2 && Sqff.GetU32(shm, 52) == 1 &&
                      Sqff.GetU32(shm, 56) == 3 && Sqff.GetU32(shm, 60) == 2,
                    "delta dirty bounding box");
                Check(PixelsEqual(shm, SqshPublisher.HeaderLength, expected),
                    "delta changes only dirty pixels");
                Check(publisher.LastCopiedBytes == 3 * 2 * 4, "delta copied-byte statistics");
                Check(AllZero(shm, 2 * SqshPublisher.HeaderLength, expected.Length),
                    "delta leaves inactive slot 1 untouched");
                byte[] oldSlot = Slice(shm, SqshPublisher.HeaderLength, expected.Length);

                const int W2 = 4, H2 = 8, Pitch2 = 24;
                byte[] resizedSource = new byte[Pitch2 * H2];
                byte[] resizedExpected = new byte[W2 * H2 * 4];
                for (int y = 0; y < H2; y++)
                    for (int x = 0; x < W2; x++)
                        for (int b = 0; b < 4; b++)
                        {
                            byte value = (byte)(0x30 + x * 7 + y * 3 + b);
                            resizedSource[y * Pitch2 + x * 4 + b] = value;
                            resizedExpected[(y * W2 + x) * 4 + b] = value;
                        }
                RectList resizedFull = new RectList(1);
                resizedFull.Add(0, 0, W2, H2);
                frame.BuildTilesForPublish(resizedFull, W2, H2, true);
                fixed (byte* resizedPtr = resizedSource) publisher.Publish(frame, resizedPtr, Pitch2);
                Check(Sqff.GetU32(shm, 8) == 3 && Sqff.GetU32(shm, 12) == 1 &&
                      Sqff.GetU32(shm, 20) == W2 && Sqff.GetU32(shm, 24) == H2 &&
                      Sqff.GetU32(shm, 48) == 0 && Sqff.GetU32(shm, 52) == 0 &&
                      Sqff.GetU32(shm, 56) == W2 && Sqff.GetU32(shm, 60) == H2,
                    "geometry change flips to slot 1 with a full dirty rectangle");
                Check(PixelsEqual(shm, 2 * SqshPublisher.HeaderLength, resizedExpected),
                    "geometry-change keyframe pixels in slot 1");
                Check(Equal(oldSlot, Slice(shm, SqshPublisher.HeaderLength, oldSlot.Length), oldSlot.Length),
                    "geometry change leaves the previously active slot intact");

                Check(publisher.Keepalive(), "idle keepalive after the first published frame");
                Check(Sqff.GetU32(shm, 0) == SqshPublisher.Magic && Sqff.GetU32(shm, 8) == 4 &&
                      Sqff.GetU32(shm, 12) == 1 && Sqff.GetU32(shm, 48) == 0 &&
                      Sqff.GetU32(shm, 52) == 0 && Sqff.GetU32(shm, 56) == 0 &&
                      Sqff.GetU32(shm, 60) == 0,
                    "idle keepalive preserves SQSH and advances seq with 0x0 zero-damage rect");
                Check(PixelsEqual(shm, 2 * SqshPublisher.HeaderLength, resizedExpected) &&
                      publisher.LastCopiedBytes == 0 && publisher.LastCopyTicks == 0,
                    "idle keepalive does not copy or modify pixels");

                publisher.Invalidate();
                Check(Sqff.GetU32(shm, 0) == 0 && Sqff.GetU32(shm, 8) == 5,
                    "ACCESS_LOST invalidation clears magic and advances seq");
                Check(!publisher.Keepalive() && Sqff.GetU32(shm, 8) == 5,
                    "invalidated SQSH rejects active-capture keepalive");
                fixed (byte* resizedPtr = resizedSource) publisher.Publish(frame, resizedPtr, Pitch2);
                Check(Sqff.GetU32(shm, 0) == SqshPublisher.Magic && Sqff.GetU32(shm, 4) == 1 &&
                      Sqff.GetU32(shm, 8) == 6 && Sqff.GetU32(shm, 20) == W2 && Sqff.GetU32(shm, 24) == H2 &&
                      Sqff.GetU32(shm, 12) == 0 && PixelsEqual(shm, SqshPublisher.HeaderLength, resizedExpected),
                    "recovery keyframe re-arms SQSH before advancing seq");
            }

            // SQSH v2 layout, BAR2 sizing, host_caps preservation, 3-slot complete-frame rotation,
            // lease state machine, drop-oldest READY, 0x0 keepalive, and resize generation bump.
            Check(SqshPublisher.VersionV2 == 2 && SqshPublisher.HeaderV2FieldsLength == 128 &&
                  SqshPublisher.Slot2OffsetField == 64 && SqshPublisher.GenerationOffset == 68 &&
                  SqshPublisher.PubTsLoOffset == 72 && SqshPublisher.PubTsHiOffset == 76 &&
                  SqshPublisher.SlotState0Offset == 80 && SqshPublisher.SlotState1Offset == 84 &&
                  SqshPublisher.SlotState2Offset == 88 && SqshPublisher.ReleaseCountOffset == 92 &&
                  SqshPublisher.HostCapsOffset == 96 && SqshPublisher.SlotFree == 0 &&
                  SqshPublisher.SlotWriting == 1 && SqshPublisher.SlotReady == 2 &&
                  SqshPublisher.SlotInUse == 3 && SqshPublisher.HostCapV2 == 1,
                "SQSH v2 constants match src/fastframe.rs byte-for-byte");
            Check(hd.Slot2Offset == 16592896 && hd.RequiredBytesV2 == 24887296 &&
                  !hd.FitsV2(16L * 1024 * 1024) && hd.FitsV2(32L * 1024 * 1024),
                "1080p SQSH v2 requires >= 32 MiB BAR2 and falls back on 16 MiB");
            SqshLayout uhd = SqshPublisher.GetLayout(3840, 2160);
            Check(uhd.RequiredBytesV2 == 99536896 &&
                  !uhd.FitsV2(64L * 1024 * 1024) && uhd.FitsV2(128L * 1024 * 1024),
                "4K SQSH v2 requires >= 128 MiB BAR2 and falls back on 64 MiB");

            byte[] shmV2 = new byte[4 * SqshPublisher.HeaderLength];
            fixed (byte* pCaps = shmV2)
            {
                Sqff.PutU32(pCaps + SqshPublisher.ReleaseCountOffset, 7);
                Sqff.PutU32(pCaps + SqshPublisher.HostCapsOffset, SqshPublisher.HostCapV2);
            }
            using (CapturedFrame frame = new CapturedFrame())
            fixed (byte* shmPtr = shmV2)
            fixed (byte* sourcePtr = source)
            using (SqshPublisher publisher = new SqshPublisher(shmPtr, shmV2.Length, 2))
            {
                Check(Sqff.GetU32(shmV2, SqshPublisher.HostCapsOffset) == SqshPublisher.HostCapV2 &&
                      Sqff.GetU32(shmV2, SqshPublisher.ReleaseCountOffset) == 7,
                    "SQSH constructor preserves host_caps and release_count");

                RectList full = new RectList(1);
                full.Add(0, 0, W, H);
                frame.BuildTilesForPublish(full, W, H, true);
                Check(publisher.Publish(frame, sourcePtr, Pitch) && publisher.UsingV2,
                    "SQSH v2 negotiated when host_caps=1 and 3 slots fit");
                Check(Sqff.GetU32(shmV2, 4) == 2 && Sqff.GetU32(shmV2, 8) == 1 &&
                      Sqff.GetU32(shmV2, 12) == 0 && Sqff.GetU32(shmV2, 64) == 3 * SqshPublisher.HeaderLength &&
                      Sqff.GetU32(shmV2, 68) == 1 &&
                      Sqff.GetU32(shmV2, SqshPublisher.SlotState0Offset) == SqshPublisher.SlotReady &&
                      Sqff.GetU32(shmV2, SqshPublisher.SlotState1Offset) == SqshPublisher.SlotFree &&
                      Sqff.GetU32(shmV2, SqshPublisher.SlotState2Offset) == SqshPublisher.SlotFree,
                    "SQSH v2 first frame publishes slot 0 READY with gen=1");
                Check(PixelsEqual(shmV2, SqshPublisher.HeaderLength, expected),
                    "SQSH v2 slot 0 holds complete frame");

                // Simulate host claiming slot 0 (READY -> IN_USE) and guest publishing a delta into slot 1.
                Sqff.PutU32(shmPtr + SqshPublisher.SlotState0Offset, SqshPublisher.SlotInUse);
                source[0] ^= 0x55;
                expected[0] ^= 0x55;
                RectList delta = new RectList(1);
                delta.Add(0, 0, 1, 1);
                frame.BuildTilesForPublish(delta, W, H, false);
                Check(publisher.Publish(frame, sourcePtr, Pitch), "SQSH v2 delta rotates to slot 1");
                Check(Sqff.GetU32(shmV2, 8) == 2 && Sqff.GetU32(shmV2, 12) == 1 &&
                      Sqff.GetU32(shmV2, 48) == 0 && Sqff.GetU32(shmV2, 52) == 0 &&
                      Sqff.GetU32(shmV2, 56) == 1 && Sqff.GetU32(shmV2, 60) == 1 &&
                      Sqff.GetU32(shmV2, SqshPublisher.SlotState0Offset) == SqshPublisher.SlotInUse &&
                      Sqff.GetU32(shmV2, SqshPublisher.SlotState1Offset) == SqshPublisher.SlotReady,
                    "SQSH v2 preserves IN_USE slot 0, sets slot 1 READY, and preserves 1x1 dirty rect");
                Check(PixelsEqual(shmV2, 2 * SqshPublisher.HeaderLength, expected),
                    "SQSH v2 delta writes complete frame into rotated slot 1");

                // Third frame rotates to slot 2 while slot 0 is IN_USE and slot 1 is READY.
                Check(publisher.Publish(frame, sourcePtr, Pitch), "SQSH v2 rotates to slot 2");
                Check(Sqff.GetU32(shmV2, 8) == 3 && Sqff.GetU32(shmV2, 12) == 2 &&
                      Sqff.GetU32(shmV2, SqshPublisher.SlotState2Offset) == SqshPublisher.SlotReady,
                    "SQSH v2 publishes slot 2 READY");

                // Fourth frame with slot 0 still IN_USE and slots 1 & 2 READY recycles oldest READY (slot 1).
                Check(publisher.Publish(frame, sourcePtr, Pitch), "SQSH v2 recycles unconsumed READY slot");
                Check(Sqff.GetU32(shmV2, 12) == 1 &&
                      Sqff.GetU32(shmV2, SqshPublisher.SlotState0Offset) == SqshPublisher.SlotInUse &&
                      publisher.DroppedReadySlots == 1,
                    "SQSH v2 drop-oldest never touches host IN_USE slot 0");

                // Keepalive in v2 leaves active_slot and slot_state[*] untouched and writes 0x0 damage.
                Check(publisher.Keepalive(), "SQSH v2 keepalive succeeds");
                Check(Sqff.GetU32(shmV2, 8) == 5 && Sqff.GetU32(shmV2, 12) == 1 &&
                      Sqff.GetU32(shmV2, 56) == 0 && Sqff.GetU32(shmV2, 60) == 0 &&
                      Sqff.GetU32(shmV2, SqshPublisher.SlotState0Offset) == SqshPublisher.SlotInUse &&
                      Sqff.GetU32(shmV2, SqshPublisher.SlotState1Offset) == SqshPublisher.SlotReady &&
                      Sqff.GetU32(shmV2, SqshPublisher.SlotState2Offset) == SqshPublisher.SlotReady,
                    "SQSH v2 keepalive preserves active_slot and slot states with 0x0 dirty rect");

                // All 3 slots IN_USE -> guest skips without corrupting any host-leased slot.
                Sqff.PutU32(shmPtr + SqshPublisher.SlotState0Offset, SqshPublisher.SlotInUse);
                Sqff.PutU32(shmPtr + SqshPublisher.SlotState1Offset, SqshPublisher.SlotInUse);
                Sqff.PutU32(shmPtr + SqshPublisher.SlotState2Offset, SqshPublisher.SlotInUse);
                Check(!publisher.Publish(frame, sourcePtr, Pitch) && publisher.SlotBusySkips == 1 &&
                      Sqff.GetU32(shmV2, SqshPublisher.SlotState0Offset) == SqshPublisher.SlotInUse &&
                      Sqff.GetU32(shmV2, SqshPublisher.SlotState1Offset) == SqshPublisher.SlotInUse &&
                      Sqff.GetU32(shmV2, SqshPublisher.SlotState2Offset) == SqshPublisher.SlotInUse,
                    "SQSH v2 skips cleanly without overwriting any IN_USE slot when all 3 are leased");

                // Resize bumps generation and resets all slot states to FREE before publishing slot 0.
                const int W3 = 4, H3 = 4, Pitch3 = 16;
                byte[] smallSrc = new byte[Pitch3 * H3];
                RectList r3 = new RectList(1);
                r3.Add(0, 0, W3, H3);
                frame.BuildTilesForPublish(r3, W3, H3, true);
                fixed (byte* sp3 = smallSrc) Check(publisher.Publish(frame, sp3, Pitch3), "SQSH v2 resize publishes");
                Check(Sqff.GetU32(shmV2, 68) == 2 && Sqff.GetU32(shmV2, 12) == 0 &&
                      Sqff.GetU32(shmV2, SqshPublisher.SlotState0Offset) == SqshPublisher.SlotReady &&
                      Sqff.GetU32(shmV2, SqshPublisher.SlotState1Offset) == SqshPublisher.SlotFree &&
                      Sqff.GetU32(shmV2, SqshPublisher.SlotState2Offset) == SqshPublisher.SlotFree,
                    "SQSH v2 resize bumps generation and resets stale slot states");
            }

            // Host advertises v2, but BAR2 only fits 2 slots -> graceful SQSH v1 fallback.
            byte[] shmSmall = new byte[3 * SqshPublisher.HeaderLength];
            fixed (byte* pCaps = shmSmall) Sqff.PutU32(pCaps + SqshPublisher.HostCapsOffset, SqshPublisher.HostCapV2);
            using (CapturedFrame frame = new CapturedFrame())
            fixed (byte* shmPtr = shmSmall)
            fixed (byte* sourcePtr = source)
            using (SqshPublisher publisher = new SqshPublisher(shmPtr, shmSmall.Length, 0))
            {
                RectList full = new RectList(1);
                full.Add(0, 0, W, H);
                frame.BuildTilesForPublish(full, W, H, true);
                Check(publisher.Publish(frame, sourcePtr, Pitch) && !publisher.UsingV2 &&
                      Sqff.GetU32(shmSmall, 4) == 1,
                    "SQSH gracefully falls back to v1 when BAR2 cannot fit 3 slots");
            }
        }

        static bool PixelsEqual(byte[] shm, int offset, byte[] expected)
        {
            if (shm.Length < offset + expected.Length) return false;
            for (int i = 0; i < expected.Length; i++)
                if (shm[offset + i] != expected[i]) return false;
            return true;
        }

        static bool AllZero(byte[] bytes, int offset, int count)
        {
            if (bytes.Length < offset + count) return false;
            for (int i = 0; i < count; i++)
                if (bytes[offset + i] != 0) return false;
            return true;
        }

        static void TestDxgi(Options o)
        {
            List<OutputInfo> outs;
            int hr = Displays.Enumerate(out outs);
            Check(hr >= 0, "CreateDXGIFactory1/EnumAdapters1/EnumOutputs: " + HResults.Name(hr));
            if (hr < 0) return;
            foreach (OutputInfo oi in outs) Console.WriteLine("  " + oi);
            if (outs.Count == 0)
            {
                Console.WriteLine("  WARN no outputs (headless session?)");
                return;
            }
            string why;
            OutputInfo sel = Displays.Select(outs, o.Output, null, out why);
            Console.WriteLine("  selected: " + (sel != null ? sel.ToString() : "none (" + why + ")"));

            // Non-fatal live probe: exercises every vtable slot used by the capture path.
            using (Duplicator d = new Duplicator())
            using (CapturedFrame f = new CapturedFrame())
            {
                string msg;
                hr = d.Init(o, null, out msg);
                if (hr < 0)
                {
                    Console.WriteLine("  WARN duplication probe: " + msg + " (needs an interactive desktop session)");
                    return;
                }
                Console.WriteLine("  " + msg);
                CaptureStatus st = CaptureStatus.Timeout;
                for (int i = 0; i < 10 && st == CaptureStatus.Timeout; i++) st = d.Capture(100, true, f);
                if (st == CaptureStatus.Frame)
                {
                    Console.WriteLine("  captured keyframe " + f.Width + "x" + f.Height + " in " + f.TileCount + " tiles");
                    using (FrameEncoder e = new FrameEncoder(true, 0))
                    {
                        int len = e.Encode(f, 1);
                        Console.WriteLine("  encoded SQFF msg_type " + e.LastMsgType + ": " + len + " bytes (" +
                            (100.0 * len / Math.Max(1, f.PixelBytes)).ToString("F1") + "% of raw)");
                    }
                }
                else
                {
                    Console.WriteLine("  WARN duplication probe: " + st + " " + d.LastOp + " " + HResults.Name(d.LastHr));
                }
            }
        }

        static byte[] Slice(byte[] b, int off, int len)
        {
            byte[] r = new byte[len];
            Array.Copy(b, off, r, 0, len);
            return r;
        }

        static bool Equal(byte[] a, byte[] b, int n)
        {
            if (a.Length < n || b.Length < n) return false;
            for (int i = 0; i < n; i++)
                if (a[i] != b[i]) return false;
            return true;
        }

        static string Hex(byte[] b, int n)
        {
            StringBuilder sb = new StringBuilder(n * 2);
            for (int i = 0; i < n; i++) sb.Append(b[i].ToString("x2"));
            return sb.ToString();
        }
    }

    // =============================================================================================
    // Entry point
    // =============================================================================================
    internal static class Program
    {
        const string VersionString = "SelkiesWinCapture 1.2.0 (C# 5, DXGI Desktop Duplication, SQFF v1 + SQSH v1/v2)";

        static int Main(string[] args)
        {
            Options o;
            string error;
            if (!Options.TryParse(args, out o, out error))
            {
                Console.Error.WriteLine("error: " + error);
                Console.Error.Write(Options.Usage);
                return 2;
            }
            if (o.Help)
            {
                Console.Write(Options.Usage);
                return 0;
            }
            if (o.Version)
            {
                Console.WriteLine(VersionString);
                return 0;
            }
            if (o.LogFile != null)
            {
                try
                {
                    Log.Open(o.LogFile);
                }
                catch (Exception e)
                {
                    Console.Error.WriteLine("error: cannot open --log-file: " + e.Message);
                    return 1;
                }
            }
            try
            {
                if (o.SelfTest)
                {
                    if (Native.IsWindows) Native.EnableDpiAwareness();
                    return SelfTest.Run(o);
                }
                if (o.Check)
                {
                    if (Native.IsWindows) Native.EnableDpiAwareness();
                    return Preflight.Run(o);
                }
                if (!Native.IsWindows)
                {
                    Console.Error.WriteLine("error: capture requires Windows (use --check or --self-test elsewhere)");
                    return 1;
                }
                if (IntPtr.Size != 8)
                {
                    Console.Error.WriteLine("error: must run as a 64-bit process (build with /platform:x64)");
                    return 1;
                }
                Native.EnableDpiAwareness();
                return new CaptureDaemon(o).Run();
            }
            finally
            {
                Log.Close();
            }
        }
    }
}
