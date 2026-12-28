using System;

namespace BililiveRecorder.Core.Event
{
    public abstract class RecordEventArgsBase : EventArgs
    {
        // BiliLiveLoom patch: the downloader-only engine has no IRoom/RoomConfig.
        // Room-derived fields keep their defaults; FileOpenTime/FullPath/FileSize
        // and the other engine-provided values are still populated by the task.
        protected RecordEventArgsBase()
        {
        }

        public int RoomId { get; protected set; }
        public int ShortId { get; protected set; }
        public string Name { get; protected set; } = string.Empty;
        public string Title { get; protected set; } = string.Empty;
        public string AreaNameParent { get; protected set; } = string.Empty;
        public string AreaNameChild { get; protected set; } = string.Empty;

        public bool Recording { get; protected set; }
        public bool Streaming { get; protected set; }
        public bool DanmakuConnected { get; protected set; }
    }
}
