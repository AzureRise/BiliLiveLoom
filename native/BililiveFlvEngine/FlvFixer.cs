// BiliLiveLoom phase-0 prototype: FLV repair using the Flv project's fixing
// pipeline. This follows BililiveRecorder.ToolBox.Tool.Fix.FixHandler but keeps
// only the file->file path (no XML/gzip input, no CLI, no Spectre.Console).
using System;
using System.Collections.Generic;
using System.IO;
using System.IO.Pipelines;
using System.Linq;
using System.Threading;
using System.Threading.Tasks;
using BililiveRecorder.Flv;
using BililiveRecorder.Flv.Grouping;
using BililiveRecorder.Flv.Parser;
using BililiveRecorder.Flv.Pipeline;
using BililiveRecorder.Flv.Pipeline.Actions;
using BililiveRecorder.Flv.Writer;
using Microsoft.Extensions.DependencyInjection;
using Serilog;

namespace BililiveFlvEngine
{
    public sealed class FixResult
    {
        public string InputPath { get; set; } = string.Empty;

        public List<string> OutputPaths { get; set; } = new List<string>();

        /// <summary>
        /// One flag per <see cref="OutputPaths"/> entry, in the same order: true if the
        /// repaired output contains at least one real media frame, false if it contains
        /// only FLV headers / metadata / codec sequence headers / end tags, null if the
        /// probe failed. Hosts should ignore or delete outputs flagged false (a repair of
        /// metadata-only input still produces a metadata-only FLV).
        /// </summary>
        public List<bool?> OutputHasMedia { get; set; } = new List<bool?>();

        public long InputBytes { get; set; }

        public long OutputBytes { get; set; }

        /// <summary>
        /// First maxRetainedComments pipeline comments, formatted as
        /// "(Type,ActionRequired): text". Bounded; see TotalCommentCount/CommentsTruncated.
        /// </summary>
        public List<string> Comments { get; set; } = new List<string>();

        /// <summary>Total number of comments produced, including comments not retained.</summary>
        public int TotalCommentCount { get; set; }

        /// <summary>True when Comments was capped and TotalCommentCount is larger.</summary>
        public bool CommentsTruncated { get; set; }

        public int ActionRequiredComments { get; set; }

        public int UnrepairableComments { get; set; }

        public int TimestampJumpComments { get; set; }

        public int RepeatingDataComments { get; set; }

        public bool Unrepairable => this.UnrepairableComments > 0;
    }

    public static class FlvFixer
    {
        public const int DefaultMaxRetainedComments = 100;
        public const int MaxCommentLength = 512;

        /// <summary>
        /// Repairs <paramref name="inputPath"/> and writes &lt;outputBase&gt;.fix_pNNN.flv.
        /// The output is always a rewritten FLV even when no issue was found (same
        /// behaviour as upstream "fix").
        /// </summary>
        public static async Task<FixResult> FixAsync(
            string inputPath,
            string outputBasePath,
            ILogger? logger = null,
            CancellationToken cancellationToken = default,
            int maxRetainedComments = DefaultMaxRetainedComments)
        {
            cancellationToken.ThrowIfCancellationRequested();
            inputPath = Path.GetFullPath(inputPath);
            outputBasePath = Path.GetFullPath(outputBasePath);
            maxRetainedComments = Math.Max(0, maxRetainedComments);
            var outputDirectory = Path.GetDirectoryName(outputBasePath);
            if (!string.IsNullOrEmpty(outputDirectory))
                Directory.CreateDirectory(outputDirectory);

            var result = new FixResult { InputPath = inputPath };
            var memoryStreamProvider = new DefaultMemoryStreamProvider();
            var targetProvider = new FixTargetProvider(outputBasePath);
            var context = new FlvProcessingContext();
            var session = new Dictionary<object, object?>();

            try
            {
                using (var input = new FileStream(inputPath, FileMode.Open, FileAccess.Read, FileShare.Read, 4096, FileOptions.Asynchronous | FileOptions.SequentialScan))
                {
                    var tagReader = new FlvTagPipeReader(PipeReader.Create(input), memoryStreamProvider, skipData: false, logger: logger);
                    var tagWriter = new FlvTagFileWriter(targetProvider, memoryStreamProvider, logger);
                    using var grouping = new TagGroupReader(tagReader);
                    using var writer = new FlvProcessingContextWriter(tagWriter, allowMissingHeader: true, disableKeyframes: false, logger: logger);

                    var pipeline = new ProcessingPipelineBuilder()
                        .ConfigureServices(services => services.AddSingleton(new ProcessingPipelineSettings()))
                        .AddDefaultRules()
                        .AddRemoveFillerDataRule()
                        .Build();

                    while (!cancellationToken.IsCancellationRequested)
                    {
                        var group = await grouping.ReadGroupAsync(cancellationToken).ConfigureAwait(false);
                        if (group is null)
                            break;

                        context.Reset(group, session);
                        pipeline(context);

                        foreach (var comment in context.Comments)
                        {
                            result.TotalCommentCount++;
                            if (result.Comments.Count < maxRetainedComments)
                            {
                                var text = comment.ToString();
                                if (text.Length > MaxCommentLength)
                                    text = text.Substring(0, MaxCommentLength) + "...[truncated]";
                                result.Comments.Add(text);
                            }
                            if (comment.ActionRequired)
                            {
                                result.ActionRequiredComments++;
                                switch (comment.Type)
                                {
                                    case CommentType.Unrepairable:
                                        result.UnrepairableComments++;
                                        break;
                                    case CommentType.TimestampJump:
                                        result.TimestampJumpComments++;
                                        break;
                                    case CommentType.RepeatingData:
                                        result.RepeatingDataComments++;
                                        break;
                                }
                            }
                        }

                        await writer.WriteAsync(context).ConfigureAwait(false);

                        // Return pooled buffers owned by the tags produced by this group.
                        foreach (var action in context.Actions)
                        {
                            if (action is PipelineDataAction dataAction)
                            {
                                foreach (var tag in dataAction.Tags)
                                    tag.BinaryData?.Dispose();
                            }
                        }
                    }
                }

                // writer.Dispose() closed/flushed the last output part. A cancellation
                // that arrives between groups is still reported as cancellation and
                // cleans up outputs created by this call.
                cancellationToken.ThrowIfCancellationRequested();
            }
            catch (OperationCanceledException)
            {
                // BiliLiveLoom patch: do not leave partial repair outputs behind.
                foreach (var path in targetProvider.Outputs)
                {
                    try { if (File.Exists(path)) File.Delete(path); } catch { /* best effort */ }
                }
                throw;
            }

            result.OutputPaths = targetProvider.Outputs.ToList();
            result.OutputHasMedia = result.OutputPaths
                .Select(path =>
                {
                    try { return (bool?)FlvFileProbe.HasMedia(path); }
                    catch { return null; }
                })
                .ToList();
            result.InputBytes = new FileInfo(inputPath).Length;
            result.OutputBytes = result.OutputPaths.Where(File.Exists).Sum(p => new FileInfo(p).Length);
            result.CommentsTruncated = result.TotalCommentCount > result.Comments.Count;
            return result;
        }

        private sealed class FixTargetProvider : IFlvWriterTargetProvider
        {
            private readonly string outputBasePath;
            private int fileIndex = 1;

            public FixTargetProvider(string outputBasePath) => this.outputBasePath = outputBasePath;

            public List<string> Outputs { get; } = new List<string>();

            public (Stream stream, object? state) CreateOutputStream()
            {
                // Same naming scheme as upstream FixHandler: <base>.fix_p001.flv ...
                var path = Path.ChangeExtension(this.outputBasePath, $"fix_p{this.fileIndex:D3}.flv");
                this.fileIndex++;
                var stream = new FileStream(path, FileMode.CreateNew, FileAccess.ReadWrite, FileShare.Read);
                this.Outputs.Add(path);
                return (stream, null);
            }

            public Stream CreateAccompanyingTextLogStream()
            {
                var path = Path.ChangeExtension(this.outputBasePath, "txt");
                return new FileStream(path, FileMode.Append, FileAccess.Write, FileShare.Read);
            }
        }
    }
}
