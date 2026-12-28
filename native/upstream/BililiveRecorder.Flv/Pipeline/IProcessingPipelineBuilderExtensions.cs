using System;
using System.Diagnostics.CodeAnalysis;
using BililiveRecorder.Flv.Pipeline.Rules;
using Microsoft.Extensions.DependencyInjection;

namespace BililiveRecorder.Flv.Pipeline
{
    public static class IProcessingPipelineBuilderExtensions
    {
        public static IProcessingPipelineBuilder ConfigureServices(this IProcessingPipelineBuilder builder, Action<IServiceCollection> configure)
        {
            configure?.Invoke(builder.ServiceCollection);
            return builder;
        }

        // BiliLiveLoom patch: T is annotated so the reflection-based fallback below is
        // trim/AOT-annotated for external callers. The built-in rule helpers further down
        // no longer use this method (they construct the rules explicitly).
        public static IProcessingPipelineBuilder AddRule<[DynamicallyAccessedMembers(DynamicallyAccessedMemberTypes.PublicConstructors)] T>(this IProcessingPipelineBuilder builder) where T : IProcessingRule =>
            builder.AddRule((next, services) => ActivatorUtilities.GetServiceOrCreateInstance<T>(services) switch
            {
                ISimpleProcessingRule simple => context => simple.Run(context, () => next(context)),
                IFullProcessingRule full => context => full.Run(context, next),
                _ => throw new ArgumentException($"Type ({typeof(T).FullName}) does not ISimpleProcessingRule or IFullProcessingRule")
            });

        public static IProcessingPipelineBuilder AddRule<T>(this IProcessingPipelineBuilder builder, T instance) where T : IProcessingRule =>
            instance switch
            {
                ISimpleProcessingRule simple => builder.AddRule((next, services) => context => simple.Run(context, () => next(context))),
                IFullProcessingRule full => builder.AddRule((next, services) => context => full.Run(context, next)),
                _ => throw new ArgumentException($"Type ({typeof(T).FullName}) does not ISimpleProcessingRule or IFullProcessingRule")
            };

        public static IProcessingPipelineBuilder AddDefaultRules(this IProcessingPipelineBuilder builder) =>
            builder
            // BiliLiveLoom patch: instantiate the built-in rules explicitly. The previous
            // ActivatorUtilities.GetServiceOrCreateInstance<T> path is reflection-based and
            // is no longer used here, so trimming/NativeAOT does not need to keep rule
            // constructors or a dynamic DI activation path for the default pipeline.
            // HandleNewHeaderRule/HandleNewScriptRule still take ProcessingPipelineSettings,
            // resolved from the pipeline's service provider exactly like before. Rules
            // registered separately in DI are no longer picked up by this helper.
            .AddRule(new HandleEndTagRule())
            .AddRule(new HandleDelayedAudioHeaderRule())
            .AddRule(new UpdateTimestampJumpRule())
            .AddRule((next, services) =>
            {
                var rule = new HandleNewScriptRule(RequireSettings(services));
                return context => rule.Run(context, () => next(context));
            })
            .AddRule((next, services) =>
            {
                var rule = new HandleNewHeaderRule(RequireSettings(services));
                return context => rule.Run(context, () => next(context));
            })
            .AddRule(new RemoveDuplicatedChunkRule())
            ;

        public static IProcessingPipelineBuilder AddRemoveFillerDataRule(this IProcessingPipelineBuilder builder) =>
            builder.AddRule(new RemoveFillerDataRule());

        /// <summary>
        /// 添加只录音频规则（根据条件）
        /// </summary>
        /// <param name="builder">Pipeline 构建器</param>
        /// <param name="audioOnly">是否启用只录音频模式</param>
        public static IProcessingPipelineBuilder AddAudioOnlyRule(this IProcessingPipelineBuilder builder, bool audioOnly)
        {
            if (audioOnly)
                return builder.AddRule(new AudioOnlyRule());
            return builder;
        }

        // Same failure the ActivatorUtilities path produced when no settings were registered.
        private static ProcessingPipelineSettings RequireSettings(IServiceProvider services) =>
            services.GetService<ProcessingPipelineSettings>()
            ?? throw new InvalidOperationException("Unable to resolve service for type 'BililiveRecorder.Flv.Pipeline.ProcessingPipelineSettings' while attempting to activate a pipeline rule.");
    }
}
