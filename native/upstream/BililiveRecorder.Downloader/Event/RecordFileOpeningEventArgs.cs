using System;
using Newtonsoft.Json;

namespace BililiveRecorder.Core.Event
{
    /// <summary>
    /// <see cref="EventType.FileOpening"/>
    /// </summary>
    public sealed class RecordFileOpeningEventArgs : RecordEventArgsBase, IRecordSessionEventArgs
    {
        internal RecordFileOpeningEventArgs() : base() { }

        public Guid SessionId { get; set; }

        [JsonIgnore]
        public string FullPath { get; set; } = string.Empty;

        public string RelativePath { get; set; } = string.Empty;

        public DateTimeOffset FileOpenTime { get; set; }
    }
}
