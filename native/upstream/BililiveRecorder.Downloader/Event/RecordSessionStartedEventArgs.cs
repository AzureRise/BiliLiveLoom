using System;

namespace BililiveRecorder.Core.Event
{
    /// <summary>
    /// <see cref="EventType.SessionStarted"/>
    /// </summary>
    public sealed class RecordSessionStartedEventArgs : RecordEventArgsBase, IRecordSessionEventArgs
    {
        internal RecordSessionStartedEventArgs() : base() { }

        public Guid SessionId { get; set; }
    }
}
