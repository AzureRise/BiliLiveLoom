// BiliLiveLoom patch: upstream generates GitVersionInformation with the
// GitVersion.MsBuild package. The vendored snapshot drops that build-time
// dependency and only needs the single member used by FlvTagFileWriter.
namespace BililiveRecorder.Flv
{
    internal static class GitVersionInformation
    {
        public const string FullSemVer = "0.0.0-bililiveloom-phase0";
    }
}
