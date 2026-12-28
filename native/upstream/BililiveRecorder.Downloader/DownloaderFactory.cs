using System;
using Microsoft.Extensions.DependencyInjection;
using Serilog;

namespace BililiveRecorder.Core
{
    internal class DownloaderFactory : IDownloaderFactory
    {
        private readonly IServiceProvider serviceProvider;

        public DownloaderFactory(IServiceProvider serviceProvider)
        {
            this.serviceProvider = serviceProvider;
        }

        public IDownloader CreateDownloader(DownloaderConfig downloaderConfig)
        {
            var scope = this.serviceProvider.CreateScope();
            var sp = scope.ServiceProvider;

            // BiliLiveLoom patch: construct the downloader explicitly. ActivatorUtilities
            // needs constructor reflection and is not trim/NativeAOT-safe for the
            // downloader/rules. The scope is owned and disposed by the Downloader; the
            // logger is the singleton registered by the host.
            try
            {
                return new Downloader(scope, downloaderConfig, sp.GetRequiredService<ILogger>());
            }
            catch
            {
                scope.Dispose();
                throw;
            }
        }
    }
}
