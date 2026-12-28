using System;

namespace BililiveRecorder.Core.Event
{
    /// <summary>
    /// <see cref="EventType.SessionEnded"/>
    /// </summary>
    public sealed class RecordSessionEndedEventArgs : RecordEventArgsBase, IRecordSessionEventArgs
    {
        internal RecordSessionEndedEventArgs() : base() { }

        public Guid SessionId { get; set; }
    }
}
