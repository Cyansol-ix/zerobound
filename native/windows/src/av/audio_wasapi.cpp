#include "zb_av_internal.h"

#ifdef _WIN32

#include <audioclient.h>
#include <avrt.h>
#include <mmdeviceapi.h>
#include <mmreg.h>
#include <process.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <cstring>
#include <new>

namespace {

using zb::win::av::ZbComPtr;
using zb::win::av::ZbComScope;
using zb::win::av::ZbHresultToStatus;

constexpr GUID kSubtypeIeeeFloat = {
    0x00000003, 0x0000, 0x0010, {0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71}
};
constexpr GUID kSubtypePcm = {
    0x00000001, 0x0000, 0x0010, {0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71}
};

constexpr DWORD kStreamFlagsAutoconvertPcm = 0x80000000u;
constexpr DWORD kStreamFlagsSrcDefaultQuality = 0x08000000u;

// Pre-allocated power-of-two SPSC ring buffer (frames * channels floats, zero hot-path alloc).
constexpr size_t kRingCapacitySamples = 32768;  // ~341 ms @ 48kHz stereo float32

struct Align64Index {
    alignas(64) std::atomic<size_t> value{0};
};

class ZbAudioSpscRing {
public:
    bool Init(uint16_t channels) noexcept {
        if (channels == 0) {
            return false;
        }
        channels_ = channels;
        capacity_samples_ = (kRingCapacitySamples / channels_) * channels_;
        if (capacity_samples_ == 0) {
            return false;
        }
        buffer_ = new (std::nothrow) float[capacity_samples_];
        if (buffer_ == nullptr) {
            return false;
        }
        std::memset(buffer_, 0, capacity_samples_ * sizeof(float));
        write_idx_.value.store(0, std::memory_order_relaxed);
        read_idx_.value.store(0, std::memory_order_relaxed);
        return true;
    }

    ~ZbAudioSpscRing() noexcept {
        delete[] buffer_;
        buffer_ = nullptr;
    }

    // Producer (WASAPI capture thread only)
    void PushInterleaved(const float* src, size_t sample_count) noexcept {
        if (buffer_ == nullptr || sample_count == 0 || channels_ == 0) {
            return;
        }
        const size_t aligned_req = sample_count - (sample_count % channels_);
        if (aligned_req == 0) {
            return;
        }
        const size_t w = write_idx_.value.load(std::memory_order_relaxed);
        const size_t r = read_idx_.value.load(std::memory_order_acquire);
        const size_t used = w - r;
        const size_t free_samples = (capacity_samples_ > used) ? (capacity_samples_ - used) : 0;
        size_t to_write = std::min(aligned_req, free_samples);
        to_write -= (to_write % channels_);
        if (to_write == 0) {
            return;
        }

        const size_t w_off = w % capacity_samples_;
        const size_t first = std::min(to_write, capacity_samples_ - w_off);
        if (src != nullptr) {
            std::memcpy(buffer_ + w_off, src, first * sizeof(float));
            if (to_write > first) {
                std::memcpy(buffer_, src + first, (to_write - first) * sizeof(float));
            }
        } else {
            std::memset(buffer_ + w_off, 0, first * sizeof(float));
            if (to_write > first) {
                std::memset(buffer_, 0, (to_write - first) * sizeof(float));
            }
        }
        write_idx_.value.store(w + to_write, std::memory_order_release);
    }

    // Consumer (caller read thread only)
    size_t PopInterleaved(float* dst, size_t sample_count) noexcept {
        if (buffer_ == nullptr || dst == nullptr || sample_count == 0 || channels_ == 0) {
            return 0;
        }
        const size_t aligned_req = sample_count - (sample_count % channels_);
        if (aligned_req == 0) {
            return 0;
        }
        const size_t r = read_idx_.value.load(std::memory_order_relaxed);
        const size_t w = write_idx_.value.load(std::memory_order_acquire);
        const size_t avail = w - r;
        size_t to_read = std::min(aligned_req, avail);
        to_read -= (to_read % channels_);
        if (to_read == 0) {
            return 0;
        }

        const size_t r_off = r % capacity_samples_;
        const size_t first = std::min(to_read, capacity_samples_ - r_off);
        std::memcpy(dst, buffer_ + r_off, first * sizeof(float));
        if (to_read > first) {
            std::memcpy(dst + first, buffer_, (to_read - first) * sizeof(float));
        }
        read_idx_.value.store(r + to_read, std::memory_order_release);
        return to_read;
    }

private:
    float* buffer_ = nullptr;
    uint16_t channels_ = 2;
    size_t capacity_samples_ = 0;
    Align64Index write_idx_{};
    Align64Index read_idx_{};
};

struct ZbWinWasapiContext;

class ZbMmNotificationClient final : public IMMNotificationClient {
public:
    explicit ZbMmNotificationClient(
        std::atomic<uint32_t>& gen,
        HANDLE cap_reinit_ev,
        HANDLE ren_reinit_ev
    ) noexcept
        : gen_(gen), cap_reinit_ev_(cap_reinit_ev), ren_reinit_ev_(ren_reinit_ev) {}

    ULONG STDMETHODCALLTYPE AddRef() override {
        return static_cast<ULONG>(ref_count_.fetch_add(1, std::memory_order_relaxed) + 1);
    }

    ULONG STDMETHODCALLTYPE Release() override {
        const long c = ref_count_.fetch_sub(1, std::memory_order_acq_rel) - 1;
        if (c == 0) {
            delete this;
            return 0;
        }
        return static_cast<ULONG>(c);
    }

    HRESULT STDMETHODCALLTYPE QueryInterface(REFIID riid, void** ppv) override {
        if (ppv == nullptr) {
            return E_POINTER;
        }
        if (riid == __uuidof(IUnknown) || riid == __uuidof(IMMNotificationClient)) {
            *ppv = static_cast<IMMNotificationClient*>(this);
            AddRef();
            return S_OK;
        }
        *ppv = nullptr;
        return E_NOINTERFACE;
    }

    HRESULT STDMETHODCALLTYPE OnDeviceStateChanged(LPCWSTR, DWORD dwNewState) override {
        if (dwNewState != DEVICE_STATE_ACTIVE) {
            NotifyEndpointChange();
        }
        return S_OK;
    }

    HRESULT STDMETHODCALLTYPE OnDeviceAdded(LPCWSTR) override { return S_OK; }

    HRESULT STDMETHODCALLTYPE OnDeviceRemoved(LPCWSTR) override {
        NotifyEndpointChange();
        return S_OK;
    }

    HRESULT STDMETHODCALLTYPE OnDefaultDeviceChanged(EDataFlow flow, ERole role, LPCWSTR) override {
        if (flow == eRender && role == eConsole) {
            NotifyEndpointChange();
        }
        return S_OK;
    }

    HRESULT STDMETHODCALLTYPE OnPropertyValueChanged(LPCWSTR, const PROPERTYKEY) override {
        return S_OK;
    }

private:
    void NotifyEndpointChange() noexcept {
        gen_.fetch_add(1, std::memory_order_release);
        if (cap_reinit_ev_ != nullptr) {
            SetEvent(cap_reinit_ev_);
        }
        if (ren_reinit_ev_ != nullptr) {
            SetEvent(ren_reinit_ev_);
        }
    }

    std::atomic<long> ref_count_{1};
    std::atomic<uint32_t>& gen_;
    HANDLE cap_reinit_ev_;
    HANDLE ren_reinit_ev_;
};

void FillTargetWaveFormat(WAVEFORMATEXTENSIBLE& wfx, uint32_t sample_rate, uint16_t channels) noexcept {
    std::memset(&wfx, 0, sizeof(wfx));
    wfx.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE;
    wfx.Format.nChannels = channels;
    wfx.Format.nSamplesPerSec = sample_rate;
    wfx.Format.wBitsPerSample = 32;
    wfx.Format.nBlockAlign = static_cast<WORD>(channels * 4);
    wfx.Format.nAvgBytesPerSec = sample_rate * wfx.Format.nBlockAlign;
    wfx.Format.cbSize = sizeof(WAVEFORMATEXTENSIBLE) - sizeof(WAVEFORMATEX);
    wfx.Samples.wValidBitsPerSample = 32;
    wfx.dwChannelMask = (channels == 1) ? 0x4u : 0x3u;  // SPEAKER_FRONT_CENTER or LEFT|RIGHT
    wfx.SubFormat = kSubtypeIeeeFloat;
}

bool IsFloat32Format(const WAVEFORMATEX* wfx) noexcept {
    if (wfx == nullptr) {
        return false;
    }
    if (wfx->wFormatTag == WAVE_FORMAT_IEEE_FLOAT && wfx->wBitsPerSample == 32) {
        return true;
    }
    if (wfx->wFormatTag == WAVE_FORMAT_EXTENSIBLE && wfx->cbSize >= 22) {
        const auto* ext = reinterpret_cast<const WAVEFORMATEXTENSIBLE*>(wfx);
        return ext->SubFormat == kSubtypeIeeeFloat && wfx->wBitsPerSample == 32;
    }
    return false;
}

bool IsPcm16Format(const WAVEFORMATEX* wfx) noexcept {
    if (wfx == nullptr) {
        return false;
    }
    if (wfx->wFormatTag == WAVE_FORMAT_PCM && wfx->wBitsPerSample == 16) {
        return true;
    }
    if (wfx->wFormatTag == WAVE_FORMAT_EXTENSIBLE && wfx->cbSize >= 22) {
        const auto* ext = reinterpret_cast<const WAVEFORMATEXTENSIBLE*>(wfx);
        return ext->SubFormat == kSubtypePcm && wfx->wBitsPerSample == 16;
    }
    return false;
}

struct ZbWinWasapiContext {
    uint32_t target_sample_rate = 48000;
    uint16_t target_channels = 2;

    ZbAudioSpscRing ring{};
    std::atomic<bool> stop_requested{false};
    std::atomic<bool> device_lost{false};
    std::atomic<uint32_t> device_generation{1};

    HANDLE stop_event = nullptr;
    HANDLE capture_data_event = nullptr;
    HANDLE capture_reinit_event = nullptr;
    HANDLE render_data_event = nullptr;
    HANDLE render_reinit_event = nullptr;

    HANDLE capture_thread = nullptr;
    HANDLE silent_render_thread = nullptr;

    // Pre-allocated scratch conversion buffer on capture thread (zero hot-path alloc)
    std::array<float, 8192> scratch_pcm{};

    static unsigned __stdcall CaptureThreadProc(void* arg) noexcept {
        auto* self = static_cast<ZbWinWasapiContext*>(arg);
        self->RunCaptureLoop();
        return 0;
    }

    static unsigned __stdcall SilentRenderThreadProc(void* arg) noexcept {
        auto* self = static_cast<ZbWinWasapiContext*>(arg);
        self->RunSilentRenderLoop();
        return 0;
    }

    void RunSilentRenderLoop() noexcept {
        ZbComScope com(COINIT_MULTITHREADED);
        DWORD task_idx = 0;
        HANDLE avrt_handle = AvSetMmThreadCharacteristicsW(L"Pro Audio", &task_idx);

        ZbComPtr<IMMDeviceEnumerator> local_enum;
        (void)CoCreateInstance(
            __uuidof(MMDeviceEnumerator),
            nullptr,
            CLSCTX_ALL,
            IID_PPV_ARGS(local_enum.Put()));

        while (!stop_requested.load(std::memory_order_acquire)) {
            if (!local_enum) {
                WaitForSingleObject(stop_event, 200);
                continue;
            }
            const uint32_t gen = device_generation.load(std::memory_order_acquire);

            ZbComPtr<IMMDevice> device;
            if (FAILED(local_enum->GetDefaultAudioEndpoint(eRender, eConsole, device.Put())) || !device) {
                HANDLE wait_h[2] = {stop_event, render_reinit_event};
                (void)WaitForMultipleObjects(2, wait_h, FALSE, 250);
                continue;
            }

            ZbComPtr<IAudioClient3> client3;
            ZbComPtr<IAudioClient> client;
            HRESULT hr = device->Activate(__uuidof(IAudioClient3), CLSCTX_ALL, nullptr, client3.PutVoid());
            if (SUCCEEDED(hr) && client3) {
                client.Reset(client3.Get());
                client->AddRef();
            } else {
                hr = device->Activate(__uuidof(IAudioClient), CLSCTX_ALL, nullptr, client.PutVoid());
            }
            if (FAILED(hr) || !client) {
                WaitForSingleObject(stop_event, 150);
                continue;
            }

            WAVEFORMATEX* mix_fmt = nullptr;
            if (FAILED(client->GetMixFormat(&mix_fmt)) || mix_fmt == nullptr) {
                WaitForSingleObject(stop_event, 150);
                continue;
            }

            REFERENCE_TIME default_period = 100000;  // 10ms fallback
            REFERENCE_TIME min_period = 0;
            (void)client->GetDevicePeriod(&default_period, &min_period);
            const REFERENCE_TIME chosen_period = (min_period > 0) ? min_period : default_period;

            bool initialized = false;
            if (client3) {
                UINT32 def_frames = 0, fund_frames = 0, min_frames = 0, max_frames = 0;
                if (SUCCEEDED(client3->GetSharedModeEnginePeriod(
                        mix_fmt, &def_frames, &fund_frames, &min_frames, &max_frames))) {
                    if (SUCCEEDED(client3->InitializeSharedAudioStream(
                            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                            min_frames,
                            mix_fmt,
                            nullptr))) {
                        initialized = true;
                    }
                }
            }
            if (!initialized) {
                hr = client->Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    chosen_period,
                    0,
                    mix_fmt,
                    nullptr);
                initialized = SUCCEEDED(hr);
            }
            CoTaskMemFree(mix_fmt);
            mix_fmt = nullptr;

            if (!initialized) {
                WaitForSingleObject(stop_event, 200);
                continue;
            }

            if (FAILED(client->SetEventHandle(render_data_event))) {
                WaitForSingleObject(stop_event, 200);
                continue;
            }

            UINT32 buf_frames = 0;
            (void)client->GetBufferSize(&buf_frames);
            ZbComPtr<IAudioRenderClient> render_client;
            if (FAILED(client->GetService(IID_PPV_ARGS(render_client.Put()))) || !render_client) {
                WaitForSingleObject(stop_event, 200);
                continue;
            }

            BYTE* pre_data = nullptr;
            if (buf_frames > 0 && SUCCEEDED(render_client->GetBuffer(buf_frames, &pre_data))) {
                (void)render_client->ReleaseBuffer(buf_frames, AUDCLNT_BUFFERFLAGS_SILENT);
            }
            if (FAILED(client->Start())) {
                WaitForSingleObject(stop_event, 200);
                continue;
            }

            HANDLE handles[3] = {stop_event, render_reinit_event, render_data_event};
            while (!stop_requested.load(std::memory_order_acquire) &&
                   device_generation.load(std::memory_order_acquire) == gen) {
                DWORD w = WaitForMultipleObjects(3, handles, FALSE, 250);
                if (w == WAIT_OBJECT_0 || w == WAIT_OBJECT_0 + 1) {
                    break;
                }
                UINT32 padding = 0;
                if (FAILED(client->GetCurrentPadding(&padding))) {
                    break;
                }
                const UINT32 avail = (buf_frames > padding) ? (buf_frames - padding) : 0;
                if (avail > 0) {
                    BYTE* ptr = nullptr;
                    HRESULT ghr = render_client->GetBuffer(avail, &ptr);
                    if (ghr == AUDCLNT_E_DEVICE_INVALIDATED) {
                        break;
                    }
                    if (SUCCEEDED(ghr)) {
                        (void)render_client->ReleaseBuffer(avail, AUDCLNT_BUFFERFLAGS_SILENT);
                    }
                }
            }
            (void)client->Stop();
        }

        local_enum.Reset();

        if (avrt_handle != nullptr) {
            AvRevertMmThreadCharacteristics(avrt_handle);
        }
    }

    void RunCaptureLoop() noexcept {
        ZbComScope com(COINIT_MULTITHREADED);
        DWORD task_idx = 0;
        HANDLE avrt_handle = AvSetMmThreadCharacteristicsW(L"Pro Audio", &task_idx);

        ZbComPtr<IMMDeviceEnumerator> local_enum;
        (void)CoCreateInstance(
            __uuidof(MMDeviceEnumerator),
            nullptr,
            CLSCTX_ALL,
            IID_PPV_ARGS(local_enum.Put()));

        ZbComPtr<ZbMmNotificationClient> notif_client;
        if (local_enum) {
            notif_client.Reset(new (std::nothrow) ZbMmNotificationClient(
                device_generation, capture_reinit_event, render_reinit_event));
            if (notif_client) {
                (void)local_enum->RegisterEndpointNotificationCallback(notif_client.Get());
            }
        }

        while (!stop_requested.load(std::memory_order_acquire)) {
            if (!local_enum) {
                device_lost.store(true, std::memory_order_release);
                WaitForSingleObject(stop_event, 200);
                continue;
            }
            const uint32_t gen = device_generation.load(std::memory_order_acquire);

            ZbComPtr<IMMDevice> device;
            if (FAILED(local_enum->GetDefaultAudioEndpoint(eRender, eConsole, device.Put())) || !device) {
                device_lost.store(true, std::memory_order_release);
                HANDLE wait_h[2] = {stop_event, capture_reinit_event};
                (void)WaitForMultipleObjects(2, wait_h, FALSE, 250);
                continue;
            }

            ZbComPtr<IAudioClient3> client3;
            ZbComPtr<IAudioClient> client;
            HRESULT hr = device->Activate(__uuidof(IAudioClient3), CLSCTX_ALL, nullptr, client3.PutVoid());
            if (SUCCEEDED(hr) && client3) {
                client.Reset(client3.Get());
                client->AddRef();
            } else {
                hr = device->Activate(__uuidof(IAudioClient), CLSCTX_ALL, nullptr, client.PutVoid());
            }
            if (FAILED(hr) || !client) {
                device_lost.store(true, std::memory_order_release);
                WaitForSingleObject(stop_event, 150);
                continue;
            }

            WAVEFORMATEXTENSIBLE target_wfx{};
            FillTargetWaveFormat(target_wfx, target_sample_rate, target_channels);

            REFERENCE_TIME def_period = 100000;
            REFERENCE_TIME min_period = 0;
            (void)client->GetDevicePeriod(&def_period, &min_period);
            const REFERENCE_TIME buf_duration = (min_period > 0) ? min_period : def_period;

            uint32_t dev_rate = target_sample_rate;
            uint16_t dev_channels = target_channels;
            bool dev_is_float32 = true;
            bool dev_is_pcm16 = false;

            hr = client->Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                buf_duration,
                0,
                reinterpret_cast<const WAVEFORMATEX*>(&target_wfx),
                nullptr);

            if (FAILED(hr)) {
                hr = client->Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK |
                        kStreamFlagsAutoconvertPcm | kStreamFlagsSrcDefaultQuality,
                    buf_duration,
                    0,
                    reinterpret_cast<const WAVEFORMATEX*>(&target_wfx),
                    nullptr);
            }

            if (FAILED(hr)) {
                WAVEFORMATEX* mix_fmt = nullptr;
                if (SUCCEEDED(client->GetMixFormat(&mix_fmt)) && mix_fmt != nullptr) {
                    dev_rate = mix_fmt->nSamplesPerSec;
                    dev_channels = mix_fmt->nChannels;
                    dev_is_float32 = IsFloat32Format(mix_fmt);
                    dev_is_pcm16 = IsPcm16Format(mix_fmt);
                    hr = client->Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        buf_duration,
                        0,
                        mix_fmt,
                        nullptr);
                    CoTaskMemFree(mix_fmt);
                }
            }

            if (FAILED(hr)) {
                device_lost.store(true, std::memory_order_release);
                WaitForSingleObject(stop_event, 200);
                continue;
            }

            if (FAILED(client->SetEventHandle(capture_data_event))) {
                WaitForSingleObject(stop_event, 200);
                continue;
            }

            ZbComPtr<IAudioCaptureClient> cap_client;
            if (FAILED(client->GetService(IID_PPV_ARGS(cap_client.Put()))) || !cap_client) {
                WaitForSingleObject(stop_event, 200);
                continue;
            }

            if (FAILED(client->Start())) {
                WaitForSingleObject(stop_event, 200);
                continue;
            }

            device_lost.store(false, std::memory_order_release);

            HANDLE handles[3] = {stop_event, capture_reinit_event, capture_data_event};
            while (!stop_requested.load(std::memory_order_acquire) &&
                   device_generation.load(std::memory_order_acquire) == gen) {
                DWORD w = WaitForMultipleObjects(3, handles, FALSE, 200);
                if (w == WAIT_OBJECT_0 || w == WAIT_OBJECT_0 + 1) {
                    break;
                }

                UINT32 pkt_frames = 0;
                while (!stop_requested.load(std::memory_order_acquire) &&
                       SUCCEEDED(cap_client->GetNextPacketSize(&pkt_frames)) &&
                       pkt_frames > 0) {
                    BYTE* data = nullptr;
                    UINT32 num_frames = 0;
                    DWORD flags = 0;
                    HRESULT ghr = cap_client->GetBuffer(&data, &num_frames, &flags, nullptr, nullptr);
                    if (ghr == AUDCLNT_E_DEVICE_INVALIDATED) {
                        goto reinit_endpoint;
                    }
                    if (FAILED(ghr)) {
                        break;
                    }

                    if ((flags & AUDCLNT_BUFFERFLAGS_SILENT) != 0 || data == nullptr) {
                        const size_t zero_samples = static_cast<size_t>(num_frames) * target_channels;
                        ring.PushInterleaved(nullptr, zero_samples);
                    } else if (dev_is_float32 && dev_channels == target_channels && dev_rate == target_sample_rate) {
                        ring.PushInterleaved(
                            reinterpret_cast<const float*>(data),
                            static_cast<size_t>(num_frames) * target_channels);
                    } else {
                        ConvertAndPush(
                            data,
                            num_frames,
                            dev_channels,
                            dev_rate,
                            dev_is_float32,
                            dev_is_pcm16);
                    }

                    (void)cap_client->ReleaseBuffer(num_frames);
                }
            }
        reinit_endpoint:
            (void)client->Stop();
        }

        if (local_enum && notif_client) {
            (void)local_enum->UnregisterEndpointNotificationCallback(notif_client.Get());
        }
        notif_client.Reset();
        local_enum.Reset();

        if (avrt_handle != nullptr) {
            AvRevertMmThreadCharacteristics(avrt_handle);
        }
    }

    void ConvertAndPush(
        const BYTE* data,
        UINT32 num_frames,
        uint16_t src_ch,
        uint32_t src_rate,
        bool src_float32,
        bool src_pcm16
    ) noexcept {
        if (num_frames == 0 || src_ch == 0) {
            return;
        }
        const size_t max_out_frames = scratch_pcm.size() / target_channels;
        const size_t out_frames = std::min<size_t>(
            max_out_frames,
            (static_cast<size_t>(num_frames) * target_sample_rate) / std::max(1u, src_rate));
        const size_t frames_to_emit = std::max<size_t>(1, out_frames);

        for (size_t i = 0; i < frames_to_emit; ++i) {
            const size_t src_idx = std::min<size_t>(
                num_frames - 1,
                (i * num_frames) / frames_to_emit);
            for (uint16_t c = 0; c < target_channels; ++c) {
                const uint16_t sc = std::min<uint16_t>(c, src_ch - 1);
                float sample = 0.0f;
                if (src_float32) {
                    const auto* f = reinterpret_cast<const float*>(data);
                    sample = f[src_idx * src_ch + sc];
                } else if (src_pcm16) {
                    const auto* s16 = reinterpret_cast<const int16_t*>(data);
                    sample = static_cast<float>(s16[src_idx * src_ch + sc]) / 32768.0f;
                }
                scratch_pcm[i * target_channels + c] = sample;
            }
        }
        ring.PushInterleaved(scratch_pcm.data(), frames_to_emit * target_channels);
    }

    ~ZbWinWasapiContext() noexcept {
        stop_requested.store(true, std::memory_order_release);
        if (stop_event != nullptr) {
            SetEvent(stop_event);
        }
        if (capture_thread != nullptr) {
            WaitForSingleObject(capture_thread, 3000);
            CloseHandle(capture_thread);
            capture_thread = nullptr;
        }
        if (silent_render_thread != nullptr) {
            WaitForSingleObject(silent_render_thread, 3000);
            CloseHandle(silent_render_thread);
            silent_render_thread = nullptr;
        }

        auto close_ev = [](HANDLE& h) noexcept {
            if (h != nullptr) {
                CloseHandle(h);
                h = nullptr;
            }
        };
        close_ev(stop_event);
        close_ev(capture_data_event);
        close_ev(capture_reinit_event);
        close_ev(render_data_event);
        close_ev(render_reinit_event);
    }
};

}  // namespace

extern "C" {

ZbWinStatus zb_win_wasapi_capture_create(uint32_t sample_rate, uint16_t channels, void** out_handle) {
    if (out_handle == nullptr || sample_rate == 0 || channels == 0 || channels > 8) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    *out_handle = nullptr;

    auto* ctx = new (std::nothrow) ZbWinWasapiContext();
    if (ctx == nullptr) {
        return ZB_WIN_ERR_OUT_OF_MEMORY;
    }
    ctx->target_sample_rate = sample_rate;
    ctx->target_channels = channels;

    if (!ctx->ring.Init(channels)) {
        delete ctx;
        return ZB_WIN_ERR_OUT_OF_MEMORY;
    }

    ctx->stop_event = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    ctx->capture_data_event = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    ctx->capture_reinit_event = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    ctx->render_data_event = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    ctx->render_reinit_event = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    if (!ctx->stop_event || !ctx->capture_data_event || !ctx->capture_reinit_event ||
        !ctx->render_data_event || !ctx->render_reinit_event) {
        delete ctx;
        return ZB_WIN_ERR_OUT_OF_MEMORY;
    }

    ctx->silent_render_thread = reinterpret_cast<HANDLE>(
        _beginthreadex(nullptr, 0, &ZbWinWasapiContext::SilentRenderThreadProc, ctx, 0, nullptr));
    ctx->capture_thread = reinterpret_cast<HANDLE>(
        _beginthreadex(nullptr, 0, &ZbWinWasapiContext::CaptureThreadProc, ctx, 0, nullptr));
    if (ctx->silent_render_thread == nullptr || ctx->capture_thread == nullptr) {
        delete ctx;
        return ZB_WIN_ERR_INTERNAL;
    }

    *out_handle = ctx;
    return ZB_WIN_OK;
}

ZbWinStatus zb_win_wasapi_capture_read(
    void* handle,
    float* out_pcm,
    size_t max_frames,
    size_t* out_frames
) {
    if (handle == nullptr || out_pcm == nullptr || out_frames == nullptr) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    *out_frames = 0;

    auto* ctx = static_cast<ZbWinWasapiContext*>(handle);
    if (max_frames == 0) {
        return ZB_WIN_OK;
    }

    const size_t wanted_samples = max_frames * ctx->target_channels;
    const size_t popped_samples = ctx->ring.PopInterleaved(out_pcm, wanted_samples);
    *out_frames = popped_samples / ctx->target_channels;

    if (popped_samples == 0 && ctx->device_lost.load(std::memory_order_acquire)) {
        return ZB_WIN_ERR_DEVICE_LOST;
    }
    return ZB_WIN_OK;
}

void zb_win_wasapi_capture_destroy(void* handle) {
    if (handle == nullptr) {
        return;
    }
    auto* ctx = static_cast<ZbWinWasapiContext*>(handle);
    delete ctx;
}

}  // extern "C"

#else  // !_WIN32

extern "C" {

ZbWinStatus zb_win_wasapi_capture_create(uint32_t sample_rate, uint16_t channels, void** out_handle) {
    (void)sample_rate;
    (void)channels;
    if (out_handle != nullptr) {
        *out_handle = nullptr;
    }
    return ZB_WIN_ERR_UNSUPPORTED;
}

ZbWinStatus zb_win_wasapi_capture_read(
    void* handle,
    float* out_pcm,
    size_t max_frames,
    size_t* out_frames
) {
    (void)handle;
    (void)out_pcm;
    (void)max_frames;
    if (out_frames != nullptr) {
        *out_frames = 0;
    }
    return ZB_WIN_ERR_UNSUPPORTED;
}

void zb_win_wasapi_capture_destroy(void* handle) {
    (void)handle;
}

}  // extern "C"

#endif  // _WIN32
