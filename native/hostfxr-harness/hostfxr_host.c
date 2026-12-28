// Phase-0/2/3 proof host: a plain native C host (no .NET apphost). In its default
// mode it loads the managed BililiveFlvEngine.dll into its own process via hostfxr
// and calls the [UnmanagedCallersOnly] exports. Built with -DBLF_AOT it instead
// LoadLibrary()s the NativeAOT shared library and GetProcAddress()es the very same
// exports (see scripts/verify-aot-host.ps1). Both modes run the same ABI v2
// lifecycle self-test below, so CI can prove that a linked AOT artifact actually
// runs the recording/repair paths.
//
// It exercises the ABI v2 lifecycle:
//   1. blf_engine_repair on the fixture (synchronous repair, RepairFinished event).
//   2. blf_engine_start -> callbacks -> wait -> stop/cut no-ops after completion ->
//      release -> double release rejected, recording from a tiny one-shot HTTP-FLV
//      server embedded in this process.
//
// Build (MinGW gcc from the private toolchain):
//   gcc -O2 -municode -I"<sdk-pack>\\runtimes\\win-x64\\native" \
//       -I"<native>\\BililiveFlvEngine" -lpsapi -lws2_32 \
//       -o hostfxr_host.exe hostfxr_host.c
//
// Run:
//   hostfxr_host.exe <hostfxr.dll dir> <engine output dir> <fixture.flv> <outputBase>
//
// NativeAOT variant (MSVC; see scripts/verify-aot-host.ps1):
//   cl /nologo /O2 /DBLF_AOT /I"<native>\BililiveFlvEngine" hostfxr_host.c ^
//       /Fe:aot_host.exe psapi.lib ws2_32.lib
//   aot_host.exe <BililiveFlvEngine.dll> <fixture.flv> <outputBase>
//
// outputBase is a path prefix: repair writes <outputBase>.fix_pNNN.flv and the
// recording self-test writes <outputBase>_record_PART000.flv.
//
// The host must be able to find the .NET runtime. The lead's follow-up validated
// an app-local runtime directory (hostfxr + shared framework) with DOTNET_ROOT
// pointing at it and DOTNET_MULTILEVEL_LOOKUP=0.
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <psapi.h>
#ifdef BLF_AOT
#include "blf_engine.h"
#else
#include "hostfxr.h"
#include "coreclr_delegates.h"
#include "blf_engine.h"
#endif

#ifdef BLF_AOT
#define HOST_NAME "aot_host"
#else
#define HOST_NAME "hostfxr_host"
#endif

typedef int(__cdecl* blf_version_fn)(void);
typedef int(__cdecl* blf_start_fn)(const char*, const char*, const char*, blf_event_callback, void*, blf_handle*);
typedef int(__cdecl* blf_stop_fn)(blf_handle);
typedef int(__cdecl* blf_cut_fn)(blf_handle);
typedef int(__cdecl* blf_wait_fn)(blf_handle, int);
typedef int(__cdecl* blf_release_fn)(blf_handle);
typedef int(__cdecl* blf_repair_fn)(const char*, const char*, blf_event_callback, void*);

static volatile LONG g_event_count = 0;
static volatile LONG g_part_opened = 0;
static volatile LONG g_part_closed = 0;
static volatile LONG g_session_ended = 0;

static void on_event(int event_type, const char* json, int json_len, void* user_data)
{
    (void)user_data;
    InterlockedIncrement(&g_event_count);
    if (event_type == BLF_EVENT_PART_OPENED) InterlockedIncrement(&g_part_opened);
    if (event_type == BLF_EVENT_PART_CLOSED) InterlockedIncrement(&g_part_closed);
    if (event_type == BLF_EVENT_SESSION_ENDED) InterlockedIncrement(&g_session_ended);
    // EngineEvent.Message for RepairFinished holds the bounded FixResult JSON.
    printf("[event %d] %.*s\n", event_type, json_len, json != NULL ? json : "");
    fflush(stdout);
}

static void die(const char* step, int rc)
{
    fprintf(stderr, "FAILED: %s (rc=%d / 0x%08lX)\n", step, rc, (unsigned long)(unsigned int)rc);
    exit(1);
}

static char* utf8_from_wide(const wchar_t* value)
{
    if (value == NULL) return NULL;
    int len = WideCharToMultiByte(CP_UTF8, 0, value, -1, NULL, 0, NULL, NULL);
    if (len <= 0) return NULL;
    char* out = (char*)malloc((size_t)len);
    if (out == NULL) return NULL;
    WideCharToMultiByte(CP_UTF8, 0, value, -1, out, len, NULL, NULL);
    return out;
}

#ifndef BLF_AOT
static void hostfxr_error_writer(const char_t* message)
{
    fwprintf(stderr, L"[hostfxr] %ls\n", message);
    fflush(stderr);
}

static void* get_export(load_assembly_and_get_function_pointer_fn load_assembly, const wchar_t* assembly_path, const wchar_t* managed_method)
{
    // hostfxr resolves [UnmanagedCallersOnly] methods by their *managed* method
    // name (which is why the engine's managed methods are named blf_engine_*).
    // NativeAOT exports, in contrast, are resolved by GetProcAddress(EntryPoint).
    void* fn = NULL;
    int rc = load_assembly(assembly_path, L"BililiveFlvEngine.EngineNative, BililiveFlvEngine", managed_method, UNMANAGEDCALLERSONLY_METHOD, NULL, &fn);
    if (rc != 0 || fn == NULL)
    {
        fprintf(stderr, "FAILED: load_assembly_and_get_function_pointer(%ls) rc=%d / 0x%08lX\n", managed_method, rc, (unsigned long)(unsigned int)rc);
        exit(1);
    }
    return fn;
}
#endif

// One-shot HTTP/1.1 FLV server used by the recording self-test. The fixture is
// small, so a single send loop without partial-write handling is sufficient.
typedef struct
{
    SOCKET listener;
    const wchar_t* fixture_path;
} serve_args;

static DWORD WINAPI serve_once(LPVOID parameter)
{
    serve_args* args = (serve_args*)parameter;
    SOCKET client = accept(args->listener, NULL, NULL);
    if (client == INVALID_SOCKET)
        return 1;

    char request[2048];
    int received = 0;
    while (received < (int)sizeof(request) - 1)
    {
        int n = recv(client, request + received, (int)sizeof(request) - 1 - received, 0);
        if (n <= 0)
            break;
        received += n;
        request[received] = 0;
        if (strstr(request, "\r\n\r\n") != NULL)
            break;
    }

    const char* header = "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nConnection: close\r\n\r\n";
    send(client, header, (int)strlen(header), 0);
    FILE* file = _wfopen(args->fixture_path, L"rb");
    if (file != NULL)
    {
        char chunk[16384];
        size_t n;
        while ((n = fread(chunk, 1, sizeof(chunk), file)) > 0)
            send(client, chunk, (int)n, 0);
        fclose(file);
    }
    shutdown(client, SD_SEND);
    closesocket(client);
    return 0;
}

int wmain(int argc, wchar_t** argv)
{
    blf_version_fn version = NULL;
    blf_repair_fn repair = NULL;
    blf_start_fn start_recording = NULL;
    blf_stop_fn stop_recording = NULL;
    blf_cut_fn cut_recording = NULL;
    blf_wait_fn wait_recording = NULL;
    blf_release_fn release_recording = NULL;
    const wchar_t* fixture_path = NULL;
    const wchar_t* output_base_arg = NULL;

#ifndef BLF_AOT
    if (argc < 5)
    {
        wprintf(L"usage: hostfxr_host <hostfxrDir> <engineDir> <fixture.flv> <outputBase>\n");
        return 2;
    }

    wchar_t hostfxr_path[MAX_PATH * 2];
    wchar_t runtimeconfig_path[MAX_PATH * 2];
    wchar_t assembly_path[MAX_PATH * 2];
    swprintf(hostfxr_path, MAX_PATH * 2, L"%ls\\hostfxr.dll", argv[1]);
    swprintf(runtimeconfig_path, MAX_PATH * 2, L"%ls\\BililiveFlvEngine.runtimeconfig.json", argv[2]);
    swprintf(assembly_path, MAX_PATH * 2, L"%ls\\BililiveFlvEngine.dll", argv[2]);

    HMODULE hostfxr = LoadLibraryW(hostfxr_path);
    if (hostfxr == NULL)
    {
        fprintf(stderr, "FAILED: LoadLibraryW(%ls) error=%lu\n", hostfxr_path, (unsigned long)GetLastError());
        return 1;
    }

    hostfxr_initialize_for_runtime_config_fn init = (hostfxr_initialize_for_runtime_config_fn)GetProcAddress(hostfxr, "hostfxr_initialize_for_runtime_config");
    hostfxr_get_runtime_delegate_fn get_delegate = (hostfxr_get_runtime_delegate_fn)GetProcAddress(hostfxr, "hostfxr_get_runtime_delegate");
    hostfxr_close_fn close_host = (hostfxr_close_fn)GetProcAddress(hostfxr, "hostfxr_close");
    if (init == NULL || get_delegate == NULL || close_host == NULL)
    {
        fprintf(stderr, "FAILED: hostfxr exports not found\n");
        return 1;
    }

    hostfxr_set_error_writer_fn set_error_writer = (hostfxr_set_error_writer_fn)GetProcAddress(hostfxr, "hostfxr_set_error_writer");
    if (set_error_writer != NULL)
        set_error_writer(hostfxr_error_writer);

    hostfxr_handle context = NULL;
    int rc = init(runtimeconfig_path, NULL, &context);
    if (rc != 0 || context == NULL)
        die("hostfxr_initialize_for_runtime_config", rc);

    load_assembly_and_get_function_pointer_fn load_assembly = NULL;
    rc = get_delegate(context, hdt_load_assembly_and_get_function_pointer, (void**)&load_assembly);
    if (rc != 0 || load_assembly == NULL)
        die("hostfxr_get_runtime_delegate", rc);

    version = (blf_version_fn)get_export(load_assembly, assembly_path, L"blf_engine_version");
    repair = (blf_repair_fn)get_export(load_assembly, assembly_path, L"blf_engine_repair");
    start_recording = (blf_start_fn)get_export(load_assembly, assembly_path, L"blf_engine_start");
    stop_recording = (blf_stop_fn)get_export(load_assembly, assembly_path, L"blf_engine_stop");
    cut_recording = (blf_cut_fn)get_export(load_assembly, assembly_path, L"blf_engine_cut");
    wait_recording = (blf_wait_fn)get_export(load_assembly, assembly_path, L"blf_engine_wait");
    release_recording = (blf_release_fn)get_export(load_assembly, assembly_path, L"blf_engine_release");
    fixture_path = argv[3];
    output_base_arg = argv[4];
    printf(HOST_NAME ": runtime=hostfxr engineDir=%ls\n", argv[2]);
#else
    if (argc < 4)
    {
        wprintf(L"usage: aot_host <BililiveFlvEngine.dll> <fixture.flv> <outputBase>\n");
        return 2;
    }

    HMODULE engine_module = LoadLibraryW(argv[1]);
    if (engine_module == NULL)
    {
        fprintf(stderr, "FAILED: LoadLibraryW(%ls) error=%lu\n", argv[1], (unsigned long)GetLastError());
        return 1;
    }

    version = (blf_version_fn)GetProcAddress(engine_module, "blf_engine_version");
    repair = (blf_repair_fn)GetProcAddress(engine_module, "blf_engine_repair");
    start_recording = (blf_start_fn)GetProcAddress(engine_module, "blf_engine_start");
    stop_recording = (blf_stop_fn)GetProcAddress(engine_module, "blf_engine_stop");
    cut_recording = (blf_cut_fn)GetProcAddress(engine_module, "blf_engine_cut");
    wait_recording = (blf_wait_fn)GetProcAddress(engine_module, "blf_engine_wait");
    release_recording = (blf_release_fn)GetProcAddress(engine_module, "blf_engine_release");
    if (version == NULL || repair == NULL || start_recording == NULL || stop_recording == NULL
        || cut_recording == NULL || wait_recording == NULL || release_recording == NULL)
    {
        fprintf(stderr, "FAILED: one or more blf_engine_* exports are missing from %ls\n", argv[1]);
        FreeLibrary(engine_module);
        return 1;
    }
    fixture_path = argv[2];
    output_base_arg = argv[3];
    printf(HOST_NAME ": runtime=NativeAOT library=%ls\n", argv[1]);
#endif

    int abi = version();
    printf(HOST_NAME ": engine loaded in-process; blf_engine_version() = %d (header=%d)\n", abi, BLF_ABI_VERSION);
    if (abi != BLF_ABI_VERSION)
        fprintf(stderr, "FAILED: ABI version mismatch (library=%d, header=%d)\n", abi, BLF_ABI_VERSION);

    char* input = utf8_from_wide(fixture_path);
    char* output = utf8_from_wide(output_base_arg);
    if (input == NULL || output == NULL)
    {
        fprintf(stderr, "FAILED: path conversion\n");
        return 1;
    }

    printf(HOST_NAME ": calling blf_engine_repair(%s, %s)\n", input, output);
    int outputs = repair(input, output, on_event, NULL);
    printf(HOST_NAME ": blf_engine_repair returned %d output part(s)\n", outputs);
    free(input);
    free(output);

    // --- recording through the native ABI: start -> events -> wait -> release ---
    WSADATA winsock;
    if (WSAStartup(MAKEWORD(2, 2), &winsock) != 0)
    {
        fprintf(stderr, "FAILED: WSAStartup\n");
        return 1;
    }
    SOCKET listener = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    struct sockaddr_in address;
    memset(&address, 0, sizeof(address));
    address.sin_family = AF_INET;
    address.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    address.sin_port = 0;
    if (listener == INVALID_SOCKET || bind(listener, (struct sockaddr*)&address, sizeof(address)) != 0 || listen(listener, 1) != 0)
    {
        fprintf(stderr, "FAILED: local HTTP-FLV listener setup\n");
        return 1;
    }
    int address_length = sizeof(address);
    getsockname(listener, (struct sockaddr*)&address, &address_length);
    int port = ntohs(address.sin_port);

    serve_args server_args;
    server_args.listener = listener;
    server_args.fixture_path = fixture_path;
    HANDLE server_thread = CreateThread(NULL, 0, serve_once, &server_args, 0, NULL);

    wchar_t record_base_wide[MAX_PATH * 2];
    swprintf(record_base_wide, MAX_PATH * 2, L"%ls_record.flv", output_base_arg);
    char* record_base = utf8_from_wide(record_base_wide);
    char url[128];
    snprintf(url, sizeof(url), "http://127.0.0.1:%d/live.flv", port);

    blf_handle recording_handle = 0;
    printf(HOST_NAME ": blf_engine_start(%s, %s)\n", url, record_base);
    int start_rc = start_recording(url, record_base, NULL, on_event, NULL, &recording_handle);
    printf(HOST_NAME ": blf_engine_start returned %d, handle=%llu\n", start_rc, (unsigned long long)recording_handle);

    int wait_rc = recording_handle != 0 ? wait_recording(recording_handle, 20000) : -1;
    printf(HOST_NAME ": blf_engine_wait returned %d (0=completed, 1=timeout)\n", wait_rc);

    // After completion: stop/cut must be no-ops and must not emit callbacks.
    LONG events_at_completion = g_event_count;
    int stop_rc = wait_rc == BLF_OK ? stop_recording(recording_handle) : -1;
    int cut_rc = wait_rc == BLF_OK ? cut_recording(recording_handle) : -1;
    Sleep(200);
    LONG events_after_noop = g_event_count;

    int release_rc = -1;
    if (recording_handle != 0)
    {
        int attempts = 0;
        do
        {
            release_rc = release_recording(recording_handle);
            if (release_rc == BLF_BUSY)
            {
                wait_recording(recording_handle, 100);
                Sleep(20);
            }
        } while (release_rc == BLF_BUSY && ++attempts < 50);
    }
    int double_release_rc = recording_handle != 0 ? release_recording(recording_handle) : -1;
    int stale_stop_rc = recording_handle != 0 ? stop_recording(recording_handle) : -1;

    WaitForSingleObject(server_thread, 5000);
    CloseHandle(server_thread);
    closesocket(listener);
    WSACleanup();
    free(record_base);

    wchar_t recorded_part[MAX_PATH * 2];
    swprintf(recorded_part, MAX_PATH * 2, L"%ls_record_PART000.flv", output_base_arg);
    DWORD attributes = GetFileAttributesW(recorded_part);
    int files_ok = outputs >= 1 && attributes != INVALID_FILE_ATTRIBUTES;
    int lifecycle_ok = abi == BLF_ABI_VERSION && start_rc == BLF_OK && wait_rc == BLF_OK && stop_rc == BLF_OK && cut_rc == BLF_OK
        && events_at_completion == events_after_noop && release_rc == BLF_OK
        && double_release_rc == BLF_ERR_INVALID_HANDLE && stale_stop_rc == BLF_ERR_INVALID_HANDLE;

    printf(HOST_NAME ": events opened=%ld closed=%ld sessionEnded=%ld; after completion stop=%d cut=%d, eventsBefore=%ld eventsAfter=%ld\n",
        (long)g_part_opened, (long)g_part_closed, (long)g_session_ended, stop_rc, cut_rc, (long)events_at_completion, (long)events_after_noop);
    printf(HOST_NAME ": release=%d doubleRelease=%d staleStop=%d recordedPart=%ls exists=%d\n",
        release_rc, double_release_rc, stale_stop_rc, recorded_part, attributes != INVALID_FILE_ATTRIBUTES);
    printf(HOST_NAME ": ABI lifecycle checks %s\n", lifecycle_ok ? "PASS" : "FAIL");

    PROCESS_MEMORY_COUNTERS memory_counters;
    ZeroMemory(&memory_counters, sizeof(memory_counters));
    memory_counters.cb = sizeof(memory_counters);
    if (GetProcessMemoryInfo(GetCurrentProcess(), &memory_counters, sizeof(memory_counters)))
        printf(HOST_NAME ": process peakWorkingSet=%.1f MiB\n", (double)memory_counters.PeakWorkingSetSize / (1024.0 * 1024.0));

#ifdef BLF_AOT
    FreeLibrary(engine_module);
#else
    close_host(context);
#endif
    return (files_ok && lifecycle_ok) ? 0 : 1;
}
