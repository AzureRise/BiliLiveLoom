using System;
using System.IO;

namespace BililiveFlvEngine
{
    /// <summary>
    /// Minimal FLV tag walker used to classify closed parts. It only reads tag
    /// headers and the first two payload bytes, stopping at the first real media
    /// frame, so a normal part costs a few reads and an empty trailing part (which
    /// may still contain AVC/AAC sequence headers and an end-of-sequence tag) is
    /// scanned to the end.
    /// </summary>
    internal static class FlvFileProbe
    {
        /// <summary>
        /// True if the file contains at least one media payload: an AVC NALU video
        /// tag (AVCPacketType 1) or an AAC raw audio tag (AACPacketType 1), or a
        /// non-AVC/non-AAC audio/video tag. Codec configuration headers and
        /// end-of-sequence tags alone do not count as media.
        /// </summary>
        public static bool HasMedia(string path)
        {
            using var stream = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite | FileShare.Delete);
            if (stream.Length < 13)
                return false;

            var tagHeader = new byte[11];
            var payload = new byte[2];
            long position = 13; // 9-byte FLV header + 4-byte PreviousTagSize0
            while (position + 11 <= stream.Length)
            {
                stream.Position = position;
                var read = 0;
                while (read < tagHeader.Length)
                {
                    var n = stream.Read(tagHeader, read, tagHeader.Length - read);
                    if (n <= 0)
                        return false;
                    read += n;
                }

                var tagType = tagHeader[0] & 0x1f; // reserved(2) | filter(1) | type(5)
                var dataSize = (tagHeader[1] << 16) | (tagHeader[2] << 8) | tagHeader[3];

                if (tagType == 8 || tagType == 9)
                {
                    if (dataSize > 0)
                    {
                        stream.Position = position + 11;
                        var n = stream.Read(payload, 0, Math.Min(2, dataSize));
                        if (n == 1)
                            return true; // malformed/truncated payload; be conservative
                        if (n >= 2)
                        {
                            var first = payload[0];
                            var second = payload[1];
                            if (tagType == 9)
                            {
                                // AVC: first byte = FrameType(4) | CodecID(4); second = AVCPacketType.
                                // 0=sequence header, 1=NALU, 2=end of sequence.
                                if ((first & 0x0f) != 7 || second == 1)
                                    return true;
                            }
                            else
                            {
                                // AAC: first byte high nibble = SoundFormat(10); second = AACPacketType.
                                // 0=AAC sequence header, 1=AAC raw.
                                if ((first >> 4) != 10 || second == 1)
                                    return true;
                            }
                        }
                    }
                }
                else if (tagType != 18)
                {
                    return false;
                }

                position += 11L + dataSize + 4;
            }

            return false;
        }
    }
}
