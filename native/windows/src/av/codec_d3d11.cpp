#include "zb_av_internal.h"

#ifdef _WIN32

#include <algorithm>
#include <array>
#include <cstddef>
#include <new>

namespace {

using zb::win::av::ZbComPtr;
using zb::win::av::ZbComScope;
using zb::win::av::ZbHresultToStatus;
using zb::win::av::ZbPackLuid;
using zb::win::av::ZbQpcNowUs;

// ============================================================================
// NVIDIA Video Codec SDK 12.x ABI Declarations (loaded dynamically via LoadLibraryW)
// ============================================================================

constexpr uint32_t kNvEncApiMajor = 12;
constexpr uint32_t kNvEncApiMinor = 0;
constexpr uint32_t kNvEncApiVersion = (kNvEncApiMajor | (kNvEncApiMinor << 24));
constexpr uint32_t kNvEncInfiniteGopLength = 0xFFFFFFFFu;

constexpr uint32_t NvEncStructVersion(uint32_t struct_ver) noexcept {
    return kNvEncApiVersion | (struct_ver << 16) | (0x7u << 28);
}

constexpr GUID kNvEncCodecH264Guid = {
    0x6BC82762, 0x4E63, 0x4CA4, {0xAA, 0x85, 0x1E, 0x50, 0xF3, 0x21, 0xF6, 0xBF}
};
constexpr GUID kNvEncCodecHevcGuid = {
    0x790CDC88, 0x4522, 0x4D7B, {0x94, 0x25, 0xBD, 0xA9, 0x97, 0x5F, 0x76, 0x03}
};
constexpr GUID kNvEncCodecAv1Guid = {
    0x0A352289, 0x0AA7, 0x4759, {0x86, 0x2D, 0x5D, 0x15, 0xCD, 0x16, 0xD2, 0x54}
};
constexpr GUID kNvEncPresetP1Guid = {
    0xFC0A8D3E, 0x45F8, 0x4CF8, {0x80, 0xC7, 0x29, 0x88, 0x71, 0x59, 0x0E, 0xBF}
};
constexpr GUID kNvEncPresetP3Guid = {
    0x36850110, 0x3A07, 0x441F, {0x94, 0xD5, 0x36, 0x70, 0x63, 0x1F, 0x91, 0xF6}
};

enum NVENCSTATUS : int32_t {
    NV_ENC_SUCCESS = 0,
    NV_ENC_ERR_NO_ENCODE_DEVICE = 1,
    NV_ENC_ERR_UNSUPPORTED_DEVICE = 2,
    NV_ENC_ERR_INVALID_ENCODERDEVICE = 3,
    NV_ENC_ERR_INVALID_DEVICE = 4,
    NV_ENC_ERR_DEVICE_NOT_EXIST = 5,
    NV_ENC_ERR_INVALID_PTR = 6,
    NV_ENC_ERR_INVALID_EVENT = 7,
    NV_ENC_ERR_INVALID_PARAM = 8,
    NV_ENC_ERR_INVALID_CALL = 9,
    NV_ENC_ERR_OUT_OF_MEMORY = 10,
    NV_ENC_ERR_ENCODER_NOT_INITIALIZED = 11,
    NV_ENC_ERR_UNSUPPORTED_PARAM = 12,
    NV_ENC_ERR_LOCK_BUSY = 13,
    NV_ENC_ERR_NOT_ENOUGH_BUFFER = 14,
    NV_ENC_ERR_INVALID_VERSION = 15,
    NV_ENC_ERR_MAP_FAILED = 16,
    NV_ENC_ERR_NEED_MORE_INPUT = 17,
    NV_ENC_ERR_ENCODER_BUSY = 18,
    NV_ENC_ERR_EVENT_NOT_REGISTERD = 19,
    NV_ENC_ERR_GENERIC = 20,
    NV_ENC_ERR_DEVICE_REMOVED = 24,
};

enum NV_ENC_DEVICE_TYPE : uint32_t {
    NV_ENC_DEVICE_TYPE_DIRECTX = 0x0,
};

enum NV_ENC_INPUT_RESOURCE_TYPE : uint32_t {
    NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX = 0x0,
};

enum NV_ENC_BUFFER_USAGE : uint32_t {
    NV_ENC_INPUT_IMAGE = 0x0,
};

enum NV_ENC_BUFFER_FORMAT : uint32_t {
    NV_ENC_BUFFER_FORMAT_UNDEFINED = 0x0,
    NV_ENC_BUFFER_FORMAT_NV12 = 0x1,
    NV_ENC_BUFFER_FORMAT_YUV444 = 0x100,
    NV_ENC_BUFFER_FORMAT_ARGB = 0x01000000,
    NV_ENC_BUFFER_FORMAT_ABGR = 0x10000000,
    NV_ENC_BUFFER_FORMAT_ABGR10 = 0x20000000,
    NV_ENC_BUFFER_FORMAT_YUV420_10BIT = 0x00010000,
};

enum NV_ENC_TUNING_INFO : uint32_t {
    NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY = 2,
};

enum NV_ENC_PARAMS_RC_MODE : uint32_t {
    NV_ENC_PARAMS_RC_VBR = 0x1,
    NV_ENC_PARAMS_RC_CBR = 0x2,
};

enum NV_ENC_PIC_STRUCT : uint32_t {
    NV_ENC_PIC_STRUCT_FRAME = 0x01,
};

enum NV_ENC_PIC_TYPE : uint32_t {
    NV_ENC_PIC_TYPE_P = 0x0,
    NV_ENC_PIC_TYPE_B = 0x1,
    NV_ENC_PIC_TYPE_I = 0x2,
    NV_ENC_PIC_TYPE_IDR = 0x3,
};

constexpr uint32_t NV_ENC_PIC_FLAG_FORCEINTRA = 0x1;
constexpr uint32_t NV_ENC_PIC_FLAG_FORCEIDR = 0x2;
constexpr uint32_t NV_ENC_PIC_FLAG_OUTPUT_SPSPPS = 0x4;

using NV_ENC_INPUT_PTR = void*;
using NV_ENC_OUTPUT_PTR = void*;
using NV_ENC_REGISTERED_PTR = void*;

struct NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
    uint32_t version;
    NV_ENC_DEVICE_TYPE deviceType;
    void* device;
    void* reserved;
    uint32_t apiVersion;
    uint32_t reserved1[253];
    void* reserved2[64];
};

struct NV_ENC_QP {
    uint32_t qpInterP;
    uint32_t qpInterB;
    uint32_t qpIntra;
};

struct NV_ENC_RC_PARAMS {
    uint32_t version;
    NV_ENC_PARAMS_RC_MODE rateControlMode;
    NV_ENC_QP constQP;
    uint32_t averageBitRate;
    uint32_t maxBitRate;
    uint32_t vbvBufferSize;
    uint32_t vbvInitialDelay;
    uint32_t enableMinQP : 1;
    uint32_t enableMaxQP : 1;
    uint32_t enableInitialRCQP : 1;
    uint32_t enableAQ : 1;
    uint32_t reservedBitField1 : 1;
    uint32_t enableLookahead : 1;
    uint32_t disableIadapt : 1;
    uint32_t disableBadapt : 1;
    uint32_t enableTemporalAQ : 1;
    uint32_t zeroReorderDelay : 1;
    uint32_t enableNonRefP : 1;
    uint32_t strictGOPTarget : 1;
    uint32_t aqStrength : 4;
    uint32_t reservedBitFields : 16;
    NV_ENC_QP minQP;
    NV_ENC_QP maxQP;
    NV_ENC_QP initialRCQP;
    uint32_t temporallayerIdxMask;
    uint8_t temporalLayerQP[8];
    uint8_t targetQuality;
    uint8_t targetQualityLSB;
    uint16_t lookaheadDepth;
    uint8_t lowDelayKeyFrameScale;
    uint8_t yDcQPIndexOffset;
    uint8_t uDcQPIndexOffset;
    uint8_t vDcQPIndexOffset;
    uint32_t qpMapMode;
    uint32_t multiPass;
    uint32_t alphaLayerBitrateRatio;
    uint8_t cbQPIndexOffset;
    uint8_t crQPIndexOffset;
    uint16_t reserved2;
    uint32_t reserved[4];
};

struct NV_ENC_CONFIG_H264_VUI_PARAMETERS {
    uint32_t overscanInfoPresentFlag;
    uint32_t overscanInfo;
    uint32_t videoSignalTypePresentFlag;
    uint32_t videoFormat;
    uint32_t videoFullRangeFlag;
    uint32_t colourDescriptionPresentFlag;
    uint32_t colourPrimaries;
    uint32_t transferCharacteristics;
    uint32_t colourMatrix;
    uint32_t chromaSampleLocationFlag;
    uint32_t chromaSampleLocationTop;
    uint32_t chromaSampleLocationBot;
    uint32_t bitstreamRestrictionFlag;
    uint32_t reserved[15];
};

struct NV_ENC_CONFIG_H264 {
    uint32_t reserved : 1;
    uint32_t enableStereoMVC : 1;
    uint32_t hierarchicalPFrames : 1;
    uint32_t hierarchicalBFrames : 1;
    uint32_t outputBufferingPeriodSEI : 1;
    uint32_t outputPictureTimingSEI : 1;
    uint32_t outputAUD : 1;
    uint32_t disableSPSPPS : 1;
    uint32_t outputFramePackingSEI : 1;
    uint32_t outputRecoveryPointSEI : 1;
    uint32_t enableIntraRefresh : 1;
    uint32_t enableConstrainedEncoding : 1;
    uint32_t repeatSPSPPS : 1;
    uint32_t enableVFR : 1;
    uint32_t enableLTR : 1;
    uint32_t qpPrimeYZeroTransformBypassFlag : 1;
    uint32_t useConstrainedIntraPred : 1;
    uint32_t enableFillerDataInsertion : 1;
    uint32_t disableSVCPrefixNalu : 1;
    uint32_t enableScalabilityInfoSEI : 1;
    uint32_t singleSliceIntraRefresh : 1;
    uint32_t enableTimeCode : 1;
    uint32_t reservedBitFields : 10;
    uint32_t level;
    uint32_t idrPeriod;
    uint32_t separateColourPlaneFlag;
    uint32_t disableDeblockingFilterIDC;
    uint32_t numTemporalLayers;
    uint32_t spsId;
    uint32_t ppsId;
    uint32_t adaptiveTransformMode;
    uint32_t fmoMode;
    uint32_t bdirectMode;
    uint32_t entropyCodingMode;
    uint32_t stereoMode;
    uint32_t intraRefreshPeriod;
    uint32_t intraRefreshCnt;
    uint32_t maxNumRefFrames;
    uint32_t sliceMode;
    uint32_t sliceModeData;
    NV_ENC_CONFIG_H264_VUI_PARAMETERS h264VUIParameters;
    uint32_t ltrNumFrames;
    uint32_t ltrTrustMode;
    uint32_t chromaFormatIDC;
    uint32_t maxTemporalLayers;
    uint32_t useBFramesAsRef;
    uint32_t numRefL0;
    uint32_t numRefL1;
    uint32_t reserved1[267];
    void* reserved2[64];
};

struct NV_ENC_CONFIG_HEVC {
    uint32_t level;
    uint32_t tier;
    uint32_t minCUSize;
    uint32_t maxCUSize;
    uint32_t useConstrainedIntraPred : 1;
    uint32_t disableDeblockAcrossSliceBoundary : 1;
    uint32_t outputBufferingPeriodSEI : 1;
    uint32_t outputPictureTimingSEI : 1;
    uint32_t outputAUD : 1;
    uint32_t enableLTR : 1;
    uint32_t disableSPSPPS : 1;
    uint32_t repeatSPSPPS : 1;
    uint32_t enableIntraRefresh : 1;
    uint32_t chromaFormatIDC : 2;
    uint32_t pixelBitDepthMinus8 : 3;
    uint32_t enableFillerDataInsertion : 1;
    uint32_t enableConstrainedEncoding : 1;
    uint32_t enableAlphaLayerEncoding : 1;
    uint32_t singleSliceIntraRefresh : 1;
    uint32_t outputRecoveryPointSEI : 1;
    uint32_t outputTimeCodeSEI : 1;
    uint32_t reserved : 12;
    uint32_t idrPeriod;
    uint32_t intraRefreshPeriod;
    uint32_t intraRefreshCnt;
    uint32_t maxNumRefFramesInDPB;
    uint32_t ltrNumFrames;
    uint32_t vpsId;
    uint32_t spsId;
    uint32_t ppsId;
    uint32_t sliceMode;
    uint32_t sliceModeData;
    uint32_t maxTemporalLayersMinus1;
    NV_ENC_CONFIG_H264_VUI_PARAMETERS hevcVUIParameters;
    uint32_t ltrTrustMode;
    uint32_t useBFramesAsRef;
    uint32_t numRefL0;
    uint32_t numRefL1;
    uint32_t reserved1[214];
    void* reserved2[64];
};

struct NV_ENC_CONFIG_AV1 {
    uint32_t level;
    uint32_t tier;
    uint32_t minPartSize;
    uint32_t maxPartSize;
    uint32_t outputAnnexBFormat : 1;
    uint32_t enableTimingInfo : 1;
    uint32_t enableDecoderModelInfo : 1;
    uint32_t enableFrameIdNumbers : 1;
    uint32_t disableSeqHdr : 1;
    uint32_t repeatSeqHdr : 1;
    uint32_t enableIntraRefresh : 1;
    uint32_t chromaFormatIDC : 2;
    uint32_t enableBitstreamPadding : 1;
    uint32_t enableCustomTileConfig : 1;
    uint32_t enableFilmGrainParams : 1;
    uint32_t inputPixelBitDepthMinus8 : 3;
    uint32_t pixelBitDepthMinus8 : 3;
    uint32_t reserved : 14;
    uint32_t idrPeriod;
    uint32_t intraRefreshPeriod;
    uint32_t intraRefreshCnt;
    uint32_t maxNumRefFramesInDPB;
    uint32_t numTileColumns;
    uint32_t numTileRows;
    uint32_t* tileWidths;
    uint32_t* tileHeights;
    uint32_t maxTemporalLayersMinus1;
    uint32_t colorPrimaries;
    uint32_t transferCharacteristics;
    uint32_t matrixCoefficients;
    uint32_t colorRange;
    uint32_t chromaSamplePosition;
    uint32_t useBFramesAsRef;
    uint32_t numFwdRefs;
    uint32_t numBwdRefs;
    uint32_t reserved1[235];
    void* reserved2[62];
};

union NV_ENC_CODEC_CONFIG {
    NV_ENC_CONFIG_H264 h264Config;
    NV_ENC_CONFIG_HEVC hevcConfig;
    NV_ENC_CONFIG_AV1 av1Config;
    uint32_t reserved[320];
};

struct NV_ENC_CONFIG {
    uint32_t version;
    GUID profileGUID;
    uint32_t gopLength;
    int32_t frameIntervalP;
    uint32_t monoChromeEncoding;
    uint32_t frameFieldMode;
    uint32_t mvPrecision;
    NV_ENC_RC_PARAMS rcParams;
    NV_ENC_CODEC_CONFIG encodeCodecConfig;
    uint32_t reserved[278];
    void* reserved2[64];
};

struct NV_ENC_INITIALIZE_PARAMS {
    uint32_t version;
    GUID encodeGUID;
    GUID presetGUID;
    uint32_t encodeWidth;
    uint32_t encodeHeight;
    uint32_t darWidth;
    uint32_t darHeight;
    uint32_t frameRateNum;
    uint32_t frameRateDen;
    uint32_t enableEncodeAsync;
    uint32_t enablePTD;
    uint32_t reportSliceOffsets : 1;
    uint32_t enableSubFrameWrite : 1;
    uint32_t enableExternalMEHints : 1;
    uint32_t enableMEOnlyMode : 1;
    uint32_t enableWeightedPrediction : 1;
    uint32_t splitEncodeMode : 4;
    uint32_t enableOutputInVidmem : 1;
    uint32_t enableReconFrameOutput : 1;
    uint32_t enableOutputStats : 1;
    uint32_t enableUniDirectionalB : 1;
    uint32_t reservedBitFields : 19;
    uint32_t privDataSize;
    uint32_t reserved;
    void* privData;
    NV_ENC_CONFIG* encodeConfig;
    uint32_t maxEncodeWidth;
    uint32_t maxEncodeHeight;
    uint32_t maxMEHintCountsPerBlock[2];
    NV_ENC_TUNING_INFO tuningInfo;
    uint32_t bufferFormat;
    uint32_t numStateBuffers;
    uint32_t outputStatsLevel;
    uint32_t reserved1[284];
    void* reserved2[64];
};

struct NV_ENC_RECONFIGURE_PARAMS {
    uint32_t version;
    NV_ENC_INITIALIZE_PARAMS reInitEncodeParams;
    uint32_t resetEncoder : 1;
    uint32_t forceIDR : 1;
    uint32_t reserved : 30;
};

struct NV_ENC_CREATE_BITSTREAM_BUFFER {
    uint32_t version;
    uint32_t size;
    uint32_t memoryHeap;
    uint32_t reserved;
    NV_ENC_OUTPUT_PTR bitstreamBuffer;
    void* bitstreamBufferPtr;
    uint32_t reserved1[58];
    void* reserved2[64];
};

struct NV_ENC_LOCK_BITSTREAM {
    uint32_t version;
    uint32_t doNotWait : 1;
    uint32_t ltrFrame : 1;
    uint32_t getRCStats : 1;
    uint32_t reservedBitFields : 29;
    NV_ENC_OUTPUT_PTR outputBitstream;
    uint32_t* sliceOffsets;
    uint32_t frameIdx;
    uint32_t hwEncodeStatus;
    uint32_t numSlices;
    uint32_t bitstreamSizeInBytes;
    uint64_t outputTimeStamp;
    uint64_t outputDuration;
    void* bitstreamBufferPtr;
    NV_ENC_PIC_TYPE pictureType;
    uint32_t pictureStruct;
    uint32_t frameAvgQP;
    uint32_t frameSatd;
    uint32_t ltrFrameIdx;
    uint32_t ltrFrameBitmap;
    uint32_t temporalId;
    uint32_t intraMBCount;
    uint32_t interMBCount;
    uint32_t averageMVX;
    uint32_t averageMVY;
    uint32_t reserved[218];
    void* reserved2[64];
};

struct NV_ENC_REGISTER_RESOURCE {
    uint32_t version;
    NV_ENC_INPUT_RESOURCE_TYPE resourceType;
    uint32_t width;
    uint32_t height;
    uint32_t pitch;
    uint32_t subResourceIndex;
    void* resourceToRegister;
    NV_ENC_REGISTERED_PTR registeredResource;
    NV_ENC_BUFFER_FORMAT bufferFormat;
    NV_ENC_BUFFER_USAGE bufferUsage;
    GUID pFencePoint;
    uint32_t reserved1[247];
    void* reserved2[60];
};

struct NV_ENC_MAP_INPUT_RESOURCE {
    uint32_t version;
    uint32_t subResourceIndex;
    void* inputResource;
    NV_ENC_REGISTERED_PTR registeredResource;
    NV_ENC_INPUT_PTR mappedResource;
    NV_ENC_BUFFER_FORMAT mappedBufferFmt;
    uint32_t reserved1[251];
    void* reserved2[63];
};

struct NV_ENC_EVENT_PARAMS {
    uint32_t version;
    void* completionEvent;
    uint32_t reserved1[255];
    void* reserved2[64];
};

struct NV_ENC_PIC_PARAMS_H264 {
    uint32_t displayPOCSyntax;
    uint32_t reserved3;
    uint32_t refPicFlag;
    uint32_t colourPlaneId;
    uint32_t forceIntraRefreshWithFrameCnt;
    uint32_t constrainedFrame : 1;
    uint32_t sliceModeDataUpdate : 1;
    uint32_t ltrMarkFrame : 1;
    uint32_t ltrUseFrames : 1;
    uint32_t reservedBitFields : 28;
    uint8_t* sliceTypeData;
    uint32_t sliceTypeArrayCnt;
    uint32_t seiPayloadArrayCnt;
    void* seiPayloadArray;
    uint32_t sliceMode;
    uint32_t sliceModeData;
    uint32_t ltrMarkFrameIdx;
    uint32_t ltrUseFrameBitmap;
    uint32_t ltrUsageMode;
    uint32_t forceIntraSliceCount;
    uint32_t* forceIntraSliceIdx;
    uint32_t reserved[242];
    void* reserved2[61];
};

struct NV_ENC_PIC_PARAMS_HEVC {
    uint32_t displayPOCSyntax;
    uint32_t refPicFlag;
    uint32_t temporalId;
    uint32_t forceIntraRefreshWithFrameCnt;
    uint32_t constrainedFrame : 1;
    uint32_t sliceModeDataUpdate : 1;
    uint32_t ltrMarkFrame : 1;
    uint32_t ltrUseFrames : 1;
    uint32_t reservedBitFields : 28;
    uint8_t* sliceTypeData;
    uint32_t sliceTypeArrayCnt;
    uint32_t sliceMode;
    uint32_t sliceModeData;
    uint32_t ltrMarkFrameIdx;
    uint32_t ltrUseFrameBitmap;
    uint32_t ltrUsageMode;
    uint32_t seiPayloadArrayCnt;
    void* seiPayloadArray;
    uint32_t reserved[245];
    void* reserved2[60];
};

struct NV_ENC_PIC_PARAMS_AV1 {
    uint32_t displayPOCSyntax;
    uint32_t refPicFlag;
    uint32_t temporalId;
    uint32_t forceIntraRefreshWithFrameCnt;
    uint32_t goldenFrameFlag : 1;
    uint32_t arfFrameFlag : 1;
    uint32_t arf2FrameFlag : 1;
    uint32_t bwdFrameFlag : 1;
    uint32_t overlayFrameFlag : 1;
    uint32_t showExistingFrameFlag : 1;
    uint32_t errorResilientModeFlag : 1;
    uint32_t tileConfigUpdate : 1;
    uint32_t enableCustomTileConfig : 1;
    uint32_t filmGrainParamsUpdate : 1;
    uint32_t reservedBitFields : 22;
    uint32_t numTileColumns;
    uint32_t numTileRows;
    uint32_t* tileWidths;
    uint32_t* tileHeights;
    uint32_t obuPayloadArrayCnt;
    void* obuPayloadArray;
    void* filmGrainParams;
    uint32_t reserved[246];
    void* reserved2[60];
};

union NV_ENC_CODEC_PIC_PARAMS {
    NV_ENC_PIC_PARAMS_H264 h264PicParams;
    NV_ENC_PIC_PARAMS_HEVC hevcPicParams;
    NV_ENC_PIC_PARAMS_AV1 av1PicParams;
    uint32_t reserved[256];
};

struct NV_ENC_PIC_PARAMS {
    uint32_t version;
    uint32_t inputWidth;
    uint32_t inputHeight;
    uint32_t inputPitch;
    uint32_t encodePicFlags;
    uint32_t frameIdx;
    uint64_t inputTimeStamp;
    uint64_t inputDuration;
    NV_ENC_INPUT_PTR inputBuffer;
    NV_ENC_OUTPUT_PTR outputBitstream;
    void* completionEvent;
    NV_ENC_BUFFER_FORMAT bufferFmt;
    NV_ENC_PIC_STRUCT pictureStruct;
    NV_ENC_PIC_TYPE pictureType;
    NV_ENC_CODEC_PIC_PARAMS codecPicParams;
    void* meHintCountsPerBlock[2];
    void* meExternalHints;
    uint32_t reserved1[6];
    void* reserved2[2];
    int8_t* qpDeltaMap;
    uint32_t qpDeltaMapSize;
    uint32_t reservedBitFields;
    uint16_t meHintRefPicDist[2];
    uint32_t alphaLayerInputBuffer;
    void* meExternalHints2;
    uint32_t reserved3[283];
    void* reserved4[58];
};

using PfnNvEncOpenEncodeSessionEx = NVENCSTATUS(WINAPI*)(NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS*, void**);
using PfnNvEncGetEncodePresetConfigEx = NVENCSTATUS(WINAPI*)(void*, GUID, GUID, NV_ENC_TUNING_INFO, void*);
using PfnNvEncInitializeEncoder = NVENCSTATUS(WINAPI*)(void*, NV_ENC_INITIALIZE_PARAMS*);
using PfnNvEncCreateBitstreamBuffer = NVENCSTATUS(WINAPI*)(void*, NV_ENC_CREATE_BITSTREAM_BUFFER*);
using PfnNvEncDestroyBitstreamBuffer = NVENCSTATUS(WINAPI*)(void*, NV_ENC_OUTPUT_PTR);
using PfnNvEncEncodePicture = NVENCSTATUS(WINAPI*)(void*, NV_ENC_PIC_PARAMS*);
using PfnNvEncLockBitstream = NVENCSTATUS(WINAPI*)(void*, NV_ENC_LOCK_BITSTREAM*);
using PfnNvEncUnlockBitstream = NVENCSTATUS(WINAPI*)(void*, NV_ENC_OUTPUT_PTR);
using PfnNvEncRegisterResource = NVENCSTATUS(WINAPI*)(void*, NV_ENC_REGISTER_RESOURCE*);
using PfnNvEncUnregisterResource = NVENCSTATUS(WINAPI*)(void*, NV_ENC_REGISTERED_PTR);
using PfnNvEncMapInputResource = NVENCSTATUS(WINAPI*)(void*, NV_ENC_MAP_INPUT_RESOURCE*);
using PfnNvEncUnmapInputResource = NVENCSTATUS(WINAPI*)(void*, NV_ENC_INPUT_PTR);
using PfnNvEncDestroyEncoder = NVENCSTATUS(WINAPI*)(void*);
using PfnNvEncRegisterAsyncEvent = NVENCSTATUS(WINAPI*)(void*, NV_ENC_EVENT_PARAMS*);
using PfnNvEncUnregisterAsyncEvent = NVENCSTATUS(WINAPI*)(void*, NV_ENC_EVENT_PARAMS*);
using PfnNvEncReconfigureEncoder = NVENCSTATUS(WINAPI*)(void*, NV_ENC_RECONFIGURE_PARAMS*);

struct NV_ENCODE_API_FUNCTION_LIST {
    uint32_t version;
    uint32_t reserved;
    void* nvEncOpenEncodeSession;
    void* nvEncGetEncodeGUIDCount;
    void* nvEncGetEncodeProfileGUIDCount;
    void* nvEncGetEncodeProfileGUIDs;
    void* nvEncGetEncodeGUIDs;
    void* nvEncGetInputFormatCount;
    void* nvEncGetInputFormats;
    void* nvEncGetEncodeCaps;
    void* nvEncGetEncodePresetCount;
    void* nvEncGetEncodePresetGUIDs;
    void* nvEncGetEncodePresetConfig;
    PfnNvEncInitializeEncoder nvEncInitializeEncoder;
    void* nvEncCreateInputBuffer;
    void* nvEncDestroyInputBuffer;
    PfnNvEncCreateBitstreamBuffer nvEncCreateBitstreamBuffer;
    PfnNvEncDestroyBitstreamBuffer nvEncDestroyBitstreamBuffer;
    void* nvEncLockInputBuffer;
    void* nvEncUnlockInputBuffer;
    PfnNvEncEncodePicture nvEncEncodePicture;
    PfnNvEncLockBitstream nvEncLockBitstream;
    PfnNvEncUnlockBitstream nvEncUnlockBitstream;
    void* nvEncGetEncodeStats;
    void* nvEncGetSequenceParams;
    PfnNvEncRegisterAsyncEvent nvEncRegisterAsyncEvent;
    PfnNvEncUnregisterAsyncEvent nvEncUnregisterAsyncEvent;
    PfnNvEncMapInputResource nvEncMapInputResource;
    PfnNvEncUnmapInputResource nvEncUnmapInputResource;
    PfnNvEncDestroyEncoder nvEncDestroyEncoder;
    void* nvEncInvalidateRefFrames;
    PfnNvEncOpenEncodeSessionEx nvEncOpenEncodeSessionEx;
    PfnNvEncRegisterResource nvEncRegisterResource;
    PfnNvEncUnregisterResource nvEncUnregisterResource;
    PfnNvEncReconfigureEncoder nvEncReconfigureEncoder;
    void* nvEncCreateMVBuffer;
    void* nvEncDestroyMVBuffer;
    void* nvEncRunMotionEstimationOnly;
    void* nvEncGetLastErrorString;
    void* nvEncSetIOCudaStreams;
    PfnNvEncGetEncodePresetConfigEx nvEncGetEncodePresetConfigEx;
    void* nvEncGetSequenceParamEx;
    void* nvEncRestoreEncoderState;
    void* nvEncLookaheadPicture;
    void* reserved2[275];
};

struct NV_ENC_PRESET_CONFIG {
    uint32_t version;
    NV_ENC_CONFIG presetCfg;
    uint32_t reserved1[255];
    void* reserved2[64];
};

using PfnNvEncodeAPICreateInstance = NVENCSTATUS(WINAPI*)(NV_ENCODE_API_FUNCTION_LIST*);

// ============================================================================
// MediaFoundation Hardware MFT Fallback Declarations (loaded dynamically)
// ============================================================================

struct IMFMediaBuffer : IUnknown {
    virtual HRESULT STDMETHODCALLTYPE Lock(BYTE** ppbBuffer, DWORD* pcbMaxLength, DWORD* pcbCurrentLength) = 0;
    virtual HRESULT STDMETHODCALLTYPE Unlock() = 0;
    virtual HRESULT STDMETHODCALLTYPE GetCurrentLength(DWORD* pcbCurrentLength) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetCurrentLength(DWORD cbCurrentLength) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetMaxLength(DWORD* pcbMaxLength) = 0;
};

struct IMFSample : IUnknown {
    virtual HRESULT STDMETHODCALLTYPE GetItem(REFGUID, PROPVARIANT*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetItemType(REFGUID, uint32_t*) = 0;
    virtual HRESULT STDMETHODCALLTYPE CompareItem(REFGUID, REFPROPVARIANT, BOOL*) = 0;
    virtual HRESULT STDMETHODCALLTYPE Compare(IUnknown*, uint32_t, BOOL*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetUINT32(REFGUID, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetUINT64(REFGUID, UINT64*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetDouble(REFGUID, double*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetGUID(REFGUID, GUID*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetStringLength(REFGUID, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetString(REFGUID, LPWSTR, UINT32, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetAllocatedString(REFGUID, LPWSTR*, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetBlobSize(REFGUID, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetBlob(REFGUID, UINT8*, UINT32, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetAllocatedBlob(REFGUID, UINT8**, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetUnknown(REFGUID, REFIID, void**) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetItem(REFGUID, REFPROPVARIANT) = 0;
    virtual HRESULT STDMETHODCALLTYPE DeleteItem(REFGUID) = 0;
    virtual HRESULT STDMETHODCALLTYPE DeleteAllItems() = 0;
    virtual HRESULT STDMETHODCALLTYPE SetUINT32(REFGUID, UINT32) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetUINT64(REFGUID, UINT64) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetDouble(REFGUID, double) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetGUID(REFGUID, REFGUID) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetString(REFGUID, LPCWSTR) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetBlob(REFGUID, const UINT8*, UINT32) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetUnknown(REFGUID, IUnknown*) = 0;
    virtual HRESULT STDMETHODCALLTYPE LockStore() = 0;
    virtual HRESULT STDMETHODCALLTYPE UnlockStore() = 0;
    virtual HRESULT STDMETHODCALLTYPE GetCount(UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetItemByIndex(UINT32, GUID*, PROPVARIANT*) = 0;
    virtual HRESULT STDMETHODCALLTYPE CopyAllItems(IUnknown*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetSampleFlags(DWORD*) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetSampleFlags(DWORD) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetSampleTime(LONGLONG*) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetSampleTime(LONGLONG) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetSampleDuration(LONGLONG*) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetSampleDuration(LONGLONG) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetBufferCount(DWORD*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetBufferByIndex(DWORD, IMFMediaBuffer**) = 0;
    virtual HRESULT STDMETHODCALLTYPE ConvertToContiguousBuffer(IMFMediaBuffer**) = 0;
    virtual HRESULT STDMETHODCALLTYPE AddBuffer(IMFMediaBuffer*) = 0;
    virtual HRESULT STDMETHODCALLTYPE RemoveBufferByIndex(DWORD) = 0;
    virtual HRESULT STDMETHODCALLTYPE RemoveAllBuffers() = 0;
    virtual HRESULT STDMETHODCALLTYPE GetTotalLength(DWORD*) = 0;
    virtual HRESULT STDMETHODCALLTYPE CopyToBuffer(BYTE*, DWORD) = 0;
};

struct IMFMediaType : IUnknown {
    virtual HRESULT STDMETHODCALLTYPE GetItem(REFGUID, PROPVARIANT*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetItemType(REFGUID, uint32_t*) = 0;
    virtual HRESULT STDMETHODCALLTYPE CompareItem(REFGUID, REFPROPVARIANT, BOOL*) = 0;
    virtual HRESULT STDMETHODCALLTYPE Compare(IUnknown*, uint32_t, BOOL*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetUINT32(REFGUID, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetUINT64(REFGUID, UINT64*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetDouble(REFGUID, double*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetGUID(REFGUID, GUID*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetStringLength(REFGUID, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetString(REFGUID, LPWSTR, UINT32, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetAllocatedString(REFGUID, LPWSTR*, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetBlobSize(REFGUID, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetBlob(REFGUID, UINT8*, UINT32, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetAllocatedBlob(REFGUID, UINT8**, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetUnknown(REFGUID, REFIID, void**) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetItem(REFGUID, REFPROPVARIANT) = 0;
    virtual HRESULT STDMETHODCALLTYPE DeleteItem(REFGUID) = 0;
    virtual HRESULT STDMETHODCALLTYPE DeleteAllItems() = 0;
    virtual HRESULT STDMETHODCALLTYPE SetUINT32(REFGUID, UINT32) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetUINT64(REFGUID, UINT64) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetDouble(REFGUID, double) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetGUID(REFGUID, REFGUID) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetString(REFGUID, LPCWSTR) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetBlob(REFGUID, const UINT8*, UINT32) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetUnknown(REFGUID, IUnknown*) = 0;
    virtual HRESULT STDMETHODCALLTYPE LockStore() = 0;
    virtual HRESULT STDMETHODCALLTYPE UnlockStore() = 0;
    virtual HRESULT STDMETHODCALLTYPE GetCount(UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetItemByIndex(UINT32, GUID*, PROPVARIANT*) = 0;
    virtual HRESULT STDMETHODCALLTYPE CopyAllItems(IUnknown*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetMajorType(GUID*) = 0;
    virtual HRESULT STDMETHODCALLTYPE IsCompressedFormat(BOOL*) = 0;
    virtual HRESULT STDMETHODCALLTYPE IsEqual(IMFMediaType*, DWORD*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetRepresentation(GUID, void**) = 0;
    virtual HRESULT STDMETHODCALLTYPE FreeRepresentation(GUID, void*) = 0;
};

struct MFT_OUTPUT_STREAM_INFO {
    DWORD dwFlags;
    DWORD cbSize;
    DWORD cbAlignment;
};

struct MFT_OUTPUT_DATA_BUFFER {
    DWORD dwStreamID;
    IMFSample* pSample;
    DWORD dwStatus;
    IUnknown* pEvents;
};

struct MFT_REGISTER_TYPE_INFO {
    GUID guidMajorType;
    GUID guidSubtype;
};

struct IMFTransform : IUnknown {
    virtual HRESULT STDMETHODCALLTYPE GetStreamLimits(DWORD*, DWORD*, DWORD*, DWORD*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetStreamCount(DWORD*, DWORD*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetStreamIDs(DWORD, DWORD*, DWORD, DWORD*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetInputStreamInfo(DWORD, void*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetOutputStreamInfo(DWORD, MFT_OUTPUT_STREAM_INFO*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetAttributes(void**) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetInputStreamAttributes(DWORD, void**) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetOutputStreamAttributes(DWORD, void**) = 0;
    virtual HRESULT STDMETHODCALLTYPE DeleteInputStream(DWORD) = 0;
    virtual HRESULT STDMETHODCALLTYPE AddInputStreams(DWORD, DWORD*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetInputAvailableType(DWORD, DWORD, IMFMediaType**) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetOutputAvailableType(DWORD, DWORD, IMFMediaType**) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetInputType(DWORD, IMFMediaType*, DWORD) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetOutputType(DWORD, IMFMediaType*, DWORD) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetInputCurrentType(DWORD, IMFMediaType**) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetOutputCurrentType(DWORD, IMFMediaType**) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetInputStatus(DWORD, DWORD*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetOutputStatus(DWORD*) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetOutputBounds(LONGLONG, LONGLONG) = 0;
    virtual HRESULT STDMETHODCALLTYPE ProcessEvent(DWORD, IUnknown*) = 0;
    virtual HRESULT STDMETHODCALLTYPE ProcessMessage(uint32_t, ULONG_PTR) = 0;
    virtual HRESULT STDMETHODCALLTYPE ProcessInput(DWORD, IMFSample*, DWORD) = 0;
    virtual HRESULT STDMETHODCALLTYPE ProcessOutput(DWORD, DWORD, MFT_OUTPUT_DATA_BUFFER*, DWORD*) = 0;
};

struct IMFActivate : IUnknown {
    virtual HRESULT STDMETHODCALLTYPE GetItem(REFGUID, PROPVARIANT*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetItemType(REFGUID, uint32_t*) = 0;
    virtual HRESULT STDMETHODCALLTYPE CompareItem(REFGUID, REFPROPVARIANT, BOOL*) = 0;
    virtual HRESULT STDMETHODCALLTYPE Compare(IUnknown*, uint32_t, BOOL*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetUINT32(REFGUID, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetUINT64(REFGUID, UINT64*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetDouble(REFGUID, double*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetGUID(REFGUID, GUID*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetStringLength(REFGUID, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetString(REFGUID, LPWSTR, UINT32, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetAllocatedString(REFGUID, LPWSTR*, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetBlobSize(REFGUID, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetBlob(REFGUID, UINT8*, UINT32, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetAllocatedBlob(REFGUID, UINT8**, UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetUnknown(REFGUID, REFIID, void**) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetItem(REFGUID, REFPROPVARIANT) = 0;
    virtual HRESULT STDMETHODCALLTYPE DeleteItem(REFGUID) = 0;
    virtual HRESULT STDMETHODCALLTYPE DeleteAllItems() = 0;
    virtual HRESULT STDMETHODCALLTYPE SetUINT32(REFGUID, UINT32) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetUINT64(REFGUID, UINT64) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetDouble(REFGUID, double) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetGUID(REFGUID, REFGUID) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetString(REFGUID, LPCWSTR) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetBlob(REFGUID, const UINT8*, UINT32) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetUnknown(REFGUID, IUnknown*) = 0;
    virtual HRESULT STDMETHODCALLTYPE LockStore() = 0;
    virtual HRESULT STDMETHODCALLTYPE UnlockStore() = 0;
    virtual HRESULT STDMETHODCALLTYPE GetCount(UINT32*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetItemByIndex(UINT32, GUID*, PROPVARIANT*) = 0;
    virtual HRESULT STDMETHODCALLTYPE CopyAllItems(IUnknown*) = 0;
    virtual HRESULT STDMETHODCALLTYPE ActivateObject(REFIID, void**) = 0;
    virtual HRESULT STDMETHODCALLTYPE ShutdownObject() = 0;
    virtual HRESULT STDMETHODCALLTYPE DetachObject() = 0;
};

struct IMFDXGIDeviceManager : IUnknown {
    virtual HRESULT STDMETHODCALLTYPE CloseDeviceHandle(HANDLE) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetVideoService(HANDLE, REFIID, void**) = 0;
    virtual HRESULT STDMETHODCALLTYPE LockDevice(HANDLE, REFIID, void**, BOOL) = 0;
    virtual HRESULT STDMETHODCALLTYPE OpenDeviceHandle(HANDLE*) = 0;
    virtual HRESULT STDMETHODCALLTYPE ResetDevice(IUnknown*, UINT) = 0;
    virtual HRESULT STDMETHODCALLTYPE TestDevice(HANDLE) = 0;
    virtual HRESULT STDMETHODCALLTYPE UnlockDevice(HANDLE, BOOL) = 0;
};

struct ICodecAPI : IUnknown {
    virtual HRESULT STDMETHODCALLTYPE IsSupported(const GUID*) = 0;
    virtual HRESULT STDMETHODCALLTYPE IsModifiable(const GUID*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetParameterRange(const GUID*, VARIANT*, VARIANT*, VARIANT*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetParameterValues(const GUID*, VARIANT**, ULONG*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetDefaultValue(const GUID*, VARIANT*) = 0;
    virtual HRESULT STDMETHODCALLTYPE GetValue(const GUID*, VARIANT*) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetValue(const GUID*, VARIANT*) = 0;
    virtual HRESULT STDMETHODCALLTYPE RegisterForEvent(const GUID*, LONG_PTR) = 0;
    virtual HRESULT STDMETHODCALLTYPE UnregisterForEvent(const GUID*) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetAllDefaults() = 0;
    virtual HRESULT STDMETHODCALLTYPE SetAllSettings(IStream*) = 0;
    virtual HRESULT STDMETHODCALLTYPE SetAllSettingsWithNotify(IStream*, GUID**, ULONG*) = 0;
};

constexpr GUID kIidImfTransform = {
    0xBF94C121, 0x5B05, 0x4E6F, {0x80, 0x00, 0xBA, 0x59, 0x89, 0x61, 0x41, 0x4D}
};
constexpr GUID kIidICodecApi = {
    0x901DB4C7, 0x31CE, 0x41A2, {0x85, 0xDC, 0x8F, 0xA0, 0xBF, 0x41, 0xB8, 0xDA}
};
constexpr GUID kMfCategoryVideoEncoder = {
    0xF79EAC7D, 0xE545, 0x4387, {0xBD, 0xEE, 0xD6, 0x47, 0xD7, 0xBD, 0xE4, 0x2A}
};
constexpr GUID kMfMediaTypeVideo = {
    0x73646976, 0x0000, 0x0010, {0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71}
};
constexpr GUID kMfVideoFormatH264 = {
    0x34363248, 0x0000, 0x0010, {0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71}
};
constexpr GUID kMfVideoFormatHevc = {
    0x43564548, 0x0000, 0x0010, {0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71}
};
constexpr GUID kMfVideoFormatAv1 = {
    0x31305641, 0x0000, 0x0010, {0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71}
};
constexpr GUID kMfVideoFormatNv12 = {
    0x3231564E, 0x0000, 0x0010, {0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71}
};
constexpr GUID kMfMtMajorType = {
    0x48EBA18E, 0xF8C9, 0x4687, {0xBF, 0x11, 0x0A, 0x74, 0xC9, 0xF9, 0x6A, 0x8F}
};
constexpr GUID kMfMtSubtype = {
    0xF7E34C9A, 0x42E8, 0x4714, {0xB7, 0x4B, 0xCB, 0x29, 0xD7, 0x2C, 0x35, 0xE5}
};
constexpr GUID kMfMtAvgBitrate = {
    0x20332624, 0xFB0D, 0x4D9E, {0xBD, 0x0D, 0xCB, 0xF6, 0x78, 0x6C, 0x10, 0x2E}
};
constexpr GUID kMfMtFrameSize = {
    0x1652C33D, 0xD6B2, 0x4012, {0xB8, 0x34, 0x72, 0x03, 0x08, 0x49, 0xA3, 0x7D}
};
constexpr GUID kMfMtFrameRate = {
    0xC459A2E8, 0x3D2C, 0x4E44, {0xB1, 0x35, 0xBA, 0xFA, 0x51, 0x41, 0xEF, 0x9A}
};
constexpr GUID kMfMtInterlaceMode = {
    0xE2724BB8, 0xE676, 0x4806, {0xB4, 0xB2, 0xA8, 0xD6, 0xEF, 0xB4, 0x4F, 0xDD}
};
constexpr GUID kCodecApiAvLowLatencyMode = {
    0x9C27891A, 0xED7A, 0x40E1, {0x88, 0xE8, 0xB2, 0x27, 0x27, 0xA0, 0x24, 0xEE}
};
constexpr GUID kCodecApiAvEncCommonRateControlMode = {
    0x1C0608E9, 0x370C, 0x4710, {0x8A, 0x58, 0xCB, 0x61, 0x81, 0xC4, 0x24, 0x23}
};
constexpr GUID kCodecApiAvEncCommonMeanBitRate = {
    0xF7222374, 0x2144, 0x4815, {0xB5, 0x50, 0xA3, 0x7F, 0x8E, 0x12, 0xEE, 0x52}
};
constexpr GUID kCodecApiAvEncCommonMaxBitRate = {
    0x9651EAE4, 0x39B9, 0x4EBF, {0x85, 0xEF, 0xD7, 0xF4, 0x44, 0xEC, 0x74, 0x65}
};
constexpr GUID kCodecApiAvEncMpvDefaultBPictureCount = {
    0x8D390AAC, 0xDC5C, 0x4200, {0xB5, 0x7F, 0x81, 0x4D, 0x04, 0xBA, 0xBA, 0xB2}
};
constexpr GUID kCodecApiAvEncMpvGopSize = {
    0x95F31B26, 0x95A4, 0x41AA, {0x93, 0x03, 0x24, 0x6A, 0x7F, 0xC6, 0xEE, 0xF1}
};
constexpr GUID kCodecApiAvEncCommonBufferSize = {
    0x0DB96574, 0xB6A4, 0x4C8B, {0x81, 0x06, 0x37, 0x73, 0xDE, 0x03, 0x10, 0xCD}
};
constexpr GUID kCodecApiAvEncVideoGradualIntraRefresh = {
    0x8F347DEE, 0xCB0D, 0x49BA, {0xB4, 0x62, 0xDB, 0x69, 0x27, 0xEE, 0x21, 0x01}
};
constexpr GUID kCodecApiAvEncVideoForceKeyFrame = {
    0x398C1B98, 0x8353, 0x475A, {0x9E, 0xF2, 0x8F, 0x26, 0x5D, 0x26, 0x03, 0x45}
};

constexpr uint32_t kMfVersion = (0x0002u << 16) | 0x0070u;
constexpr uint32_t kMfEnumFlagHardware = 0x00000004u;
constexpr uint32_t kMfEnumFlagSortAndFilter = 0x00000040u;
constexpr uint32_t kMftMsgNotifyBeginStreaming = 0x10000000u;
constexpr uint32_t kMftMsgNotifyStartOfStream = 0x10000003u;
constexpr uint32_t kMftMsgSetD3dManager = 0x00000002u;
constexpr uint32_t kMftOutputStatusSampleReady = 0x00000001u;
constexpr uint32_t kMfETransformNeedMoreInput = 0xC00D6D72u;

using PfnMfStartup = HRESULT(WINAPI*)(ULONG, DWORD);
using PfnMfShutdown = HRESULT(WINAPI*)();
using PfnMftEnumEx = HRESULT(WINAPI*)(
    GUID, UINT32, const MFT_REGISTER_TYPE_INFO*, const MFT_REGISTER_TYPE_INFO*, IMFActivate***, UINT32*);
using PfnMfCreateDxgiDeviceManager = HRESULT(WINAPI*)(UINT*, IMFDXGIDeviceManager**);
using PfnMfCreateMediaType = HRESULT(WINAPI*)(IMFMediaType**);
using PfnMfCreateSample = HRESULT(WINAPI*)(IMFSample**);
using PfnMfCreateMemoryBuffer = HRESULT(WINAPI*)(DWORD, IMFMediaBuffer**);
using PfnMfCreateDxgiSurfaceBuffer = HRESULT(WINAPI*)(REFIID, IUnknown*, UINT, BOOL, IMFMediaBuffer**);

// ============================================================================
// AMD AMF 1.4.x Dynamic Runtime ABI Declarations (amfrt64.dll via LoadLibraryW)
// ============================================================================

using AMF_RESULT = int32_t;
constexpr AMF_RESULT AMF_OK = 0;
constexpr AMF_RESULT AMF_REPEAT = 24;
constexpr AMF_RESULT AMF_NEED_MORE_INPUT = 44;

constexpr uint64_t kAmfFullVersion = (1ULL << 48) | (4ULL << 32) | (30ULL << 16) | 0ULL;

enum AMF_SURFACE_FORMAT : int32_t {
    AMF_SURFACE_UNKNOWN = 0,
    AMF_SURFACE_NV12 = 1,
    AMF_SURFACE_BGRA = 3,
    AMF_SURFACE_RGBA = 5,
    AMF_SURFACE_P010 = 10,
};

enum AMF_MEMORY_TYPE : int32_t {
    AMF_MEMORY_UNKNOWN = 0,
    AMF_MEMORY_DX11 = 3,
};

enum AMF_DX_VERSION : int32_t {
    AMF_DX11_0 = 110,
    AMF_DX11_1 = 111,
};

enum AMF_VARIANT_TYPE : int32_t {
    AMF_VARIANT_EMPTY = 0,
    AMF_VARIANT_BOOL = 1,
    AMF_VARIANT_INT64 = 2,
    AMF_VARIANT_DOUBLE = 3,
    AMF_VARIANT_RECT = 4,
    AMF_VARIANT_SIZE = 5,
    AMF_VARIANT_POINT = 6,
    AMF_VARIANT_RATE = 7,
};

struct AMFSize {
    int32_t width;
    int32_t height;
};

struct AMFRate {
    uint32_t num;
    uint32_t den;
};

struct AMFRect {
    int32_t left;
    int32_t top;
    int32_t right;
    int32_t bottom;
};

struct AMFVariantStruct {
    AMF_VARIANT_TYPE type;
    union {
        bool boolValue;
        int64_t int64Value;
        double doubleValue;
        AMFRect rectValue;
        AMFSize sizeValue;
        AMFRate rateValue;
    };
};

inline AMFVariantStruct AmfVarInt64(int64_t v) noexcept {
    AMFVariantStruct s{};
    s.type = AMF_VARIANT_INT64;
    s.int64Value = v;
    return s;
}

inline AMFVariantStruct AmfVarBool(bool v) noexcept {
    AMFVariantStruct s{};
    s.type = AMF_VARIANT_BOOL;
    s.boolValue = v;
    return s;
}

inline AMFVariantStruct AmfVarSize(int32_t w, int32_t h) noexcept {
    AMFVariantStruct s{};
    s.type = AMF_VARIANT_SIZE;
    s.sizeValue = AMFSize{w, h};
    return s;
}

inline AMFVariantStruct AmfVarRate(uint32_t num, uint32_t den) noexcept {
    AMFVariantStruct s{};
    s.type = AMF_VARIANT_RATE;
    s.rateValue = AMFRate{num, den};
    return s;
}

struct AMFGuid {
    uint32_t data1;
    uint16_t data2;
    uint16_t data3;
    uint8_t data41;
    uint8_t data42;
    uint8_t data43;
    uint8_t data44;
    uint8_t data45;
    uint8_t data46;
    uint8_t data47;
    uint8_t data48;
};

constexpr AMFGuid kAmfIidBuffer = {
    0xB04B7248, 0xB6F0, 0x4321, 0xB6, 0x91, 0xBA, 0xA4, 0x74, 0x0F, 0x9F, 0xCB
};

struct AMFInterface {
    virtual int64_t STDMETHODCALLTYPE Acquire() = 0;
    virtual int64_t STDMETHODCALLTYPE Release() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE QueryInterface(const AMFGuid& interfaceID, void** ppInterface) = 0;
};

struct AMFPropertyStorage : AMFInterface {
    virtual AMF_RESULT STDMETHODCALLTYPE SetProperty(const wchar_t* name, AMFVariantStruct value) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE GetProperty(const wchar_t* name, AMFVariantStruct* pValue) const = 0;
    virtual bool STDMETHODCALLTYPE HasProperty(const wchar_t* name) const = 0;
    virtual size_t STDMETHODCALLTYPE GetPropertyCount() const = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE GetPropertyAt(size_t index, wchar_t* name, size_t nameSize, AMFVariantStruct* pValue) const = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE Clear() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE AddTo(AMFPropertyStorage* pDest, bool overwrite, bool deep) const = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE CopyTo(AMFPropertyStorage* pDest, bool deep) const = 0;
    virtual void STDMETHODCALLTYPE AddObserver(void* pObserver) = 0;
    virtual void STDMETHODCALLTYPE RemoveObserver(void* pObserver) = 0;
};

struct AMFData : AMFPropertyStorage {
    virtual AMF_MEMORY_TYPE STDMETHODCALLTYPE GetMemoryType() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE Duplicate(AMF_MEMORY_TYPE type, AMFData** ppData) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE Convert(AMF_MEMORY_TYPE type) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE Interop(AMF_MEMORY_TYPE type) = 0;
    virtual int32_t STDMETHODCALLTYPE GetDataType() = 0;
    virtual bool STDMETHODCALLTYPE IsReusable() = 0;
    virtual void STDMETHODCALLTYPE SetPts(int64_t pts) = 0;
    virtual int64_t STDMETHODCALLTYPE GetPts() = 0;
    virtual void STDMETHODCALLTYPE SetDuration(int64_t duration) = 0;
    virtual int64_t STDMETHODCALLTYPE GetDuration() = 0;
};

struct AMFBuffer : AMFData {
    virtual AMF_RESULT STDMETHODCALLTYPE SetSize(size_t newSize) = 0;
    virtual size_t STDMETHODCALLTYPE GetSize() = 0;
    virtual void* STDMETHODCALLTYPE GetNative() = 0;
};

struct AMFSurface : AMFData {};

struct AMFComponent : AMFPropertyStorage {
    virtual AMF_RESULT STDMETHODCALLTYPE Init(AMF_SURFACE_FORMAT format, int32_t width, int32_t height) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE ReInit(int32_t width, int32_t height) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE Terminate() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE Drain() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE Flush() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE SubmitInput(AMFData* pData) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE QueryOutput(AMFData** ppData) = 0;
    virtual void* STDMETHODCALLTYPE GetContext() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE SetOutputDataAllocatorCB(void* callback) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE GetCaps(void** ppCaps) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE Optimize(void* pCallback) = 0;
};

struct AMFContext : AMFPropertyStorage {
    virtual AMF_RESULT STDMETHODCALLTYPE Terminate() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE InitDX9(void* pDX9Device) = 0;
    virtual void* STDMETHODCALLTYPE GetDX9Device(AMF_DX_VERSION dxVersionRequired) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE LockDX9() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE UnlockDX9() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE InitDX11(void* pDX11Device, AMF_DX_VERSION dxVersionRequired) = 0;
    virtual void* STDMETHODCALLTYPE GetDX11Device(AMF_DX_VERSION dxVersionRequired) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE LockDX11() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE UnlockDX11() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE InitOpenCL(void* pCommandQueue) = 0;
    virtual void* STDMETHODCALLTYPE GetOpenCLContext() = 0;
    virtual void* STDMETHODCALLTYPE GetOpenCLCommandQueue() = 0;
    virtual void* STDMETHODCALLTYPE GetOpenCLDeviceID() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE GetOpenCLComputeFactory(void** ppFactory) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE InitOpenCLEx(void* pDevice) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE LockOpenCL() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE UnlockOpenCL() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE InitOpenGL(void* hOpenGLContext, void* hWindow, void* hDC) = 0;
    virtual void* STDMETHODCALLTYPE GetOpenGLContext() = 0;
    virtual void* STDMETHODCALLTYPE GetOpenGLDrawable() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE LockOpenGL() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE UnlockOpenGL() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE InitXV(void* pXVDevice) = 0;
    virtual void* STDMETHODCALLTYPE GetXVDevice() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE LockXV() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE UnlockXV() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE InitGralloc(void* pGrallocDevice) = 0;
    virtual void* STDMETHODCALLTYPE GetGrallocDevice() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE LockGralloc() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE UnlockGralloc() = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE AllocBuffer(AMF_MEMORY_TYPE type, size_t size, AMFBuffer** ppBuffer) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE AllocSurface(AMF_MEMORY_TYPE type, AMF_SURFACE_FORMAT format, int32_t width, int32_t height, AMFSurface** ppSurface) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE AllocAudioBuffer(AMF_MEMORY_TYPE type, int32_t format, int32_t samples, int32_t sampleRate, int32_t channels, void** ppAudioBuffer) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE CreateBufferFromHostNative(void* pHostBuffer, size_t size, AMFBuffer** ppBuffer, void* pObserver) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE CreateSurfaceFromHostNative(AMF_SURFACE_FORMAT format, int32_t width, int32_t height, int32_t hPitch, int32_t vPitch, void* pData, AMFSurface** ppSurface, void* pObserver) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE CreateSurfaceFromDX9Native(void* pDX9Surface, AMFSurface** ppSurface, void* pObserver) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE CreateSurfaceFromDX11Native(void* pDX11Surface, AMFSurface** ppSurface, void* pObserver) = 0;
};

struct AMFFactory {
    virtual AMF_RESULT STDMETHODCALLTYPE CreateContext(AMFContext** ppContext) = 0;
    virtual AMF_RESULT STDMETHODCALLTYPE CreateComponent(AMFContext* pContext, const wchar_t* id, AMFComponent** ppComponent) = 0;
};

using PfnAmfInit = AMF_RESULT(__cdecl*)(uint64_t version, AMFFactory** ppFactory);

// ============================================================================
// Intel oneVPL / MFX 2.x Dynamic Runtime ABI Declarations (libvpl.dll)
// ============================================================================

using mfxStatus = int32_t;
using mfxSession = void*;
using mfxLoader = void*;
using mfxConfig = void*;
using mfxSyncPoint = void*;
using mfxHDL = void*;
using mfxMemId = void*;

constexpr mfxStatus MFX_ERR_NONE = 0;
constexpr mfxStatus MFX_ERR_UNSUPPORTED = -3;
constexpr mfxStatus MFX_ERR_MEMORY_ALLOC = -4;
constexpr mfxStatus MFX_ERR_MORE_DATA = -10;
constexpr mfxStatus MFX_ERR_DEVICE_LOST = -17;
constexpr mfxStatus MFX_WRN_IN_EXECUTION = 1;
constexpr mfxStatus MFX_WRN_DEVICE_BUSY = 2;

constexpr uint32_t MFX_CODEC_AVC = 0x20435641u;   // 'AVC '
constexpr uint32_t MFX_CODEC_HEVC = 0x43564548u;  // 'HEVC'
constexpr uint32_t MFX_CODEC_AV1 = 0x20315641u;   // 'AV1 '
constexpr uint32_t MFX_FOURCC_NV12 = 0x3231564Eu; // 'NV12'
constexpr uint32_t MFX_FOURCC_P010 = 0x30313050u; // 'P010'

constexpr uint16_t MFX_IOPATTERN_IN_VIDEO_MEMORY = 0x01;
constexpr uint16_t MFX_CODINGOPTION_ON = 0x10;
constexpr uint16_t MFX_CODINGOPTION_OFF = 0x20;
constexpr uint16_t MFX_RATECONTROL_CBR = 1;
constexpr uint16_t MFX_TARGETUSAGE_BEST_SPEED = 7;
constexpr uint16_t MFX_CHROMAFORMAT_YUV420 = 1;
constexpr uint16_t MFX_PICSTRUCT_PROGRESSIVE = 0x01;
constexpr uint16_t MFX_FRAMETYPE_IDR = 0x0040;
constexpr uint16_t MFX_FRAMETYPE_I = 0x0001;
constexpr uint16_t MFX_FRAMETYPE_REF = 0x0020;
constexpr uint16_t MFX_REFRESH_HORIZONTAL = 2;
constexpr uint32_t MFX_HANDLE_D3D11_DEVICE = 3;
constexpr uint32_t MFX_ACCEL_MODE_VIA_D3D11 = 0x0300u;
constexpr uint32_t kMaxVplBusyRetries = 50;

constexpr uint32_t MFX_EXTBUFF_CODING_OPTION2 = 0x324F4443u;  // 'CDO2'
constexpr uint32_t MFX_EXTBUFF_CODING_OPTION3 = 0x334F4443u;  // 'CDO3'

enum mfxVariantType : uint32_t {
    MFX_VARIANT_TYPE_U32 = 5,
};

struct mfxVariant {
    struct {
        uint16_t Minor;
        uint16_t Major;
    } Version;
    mfxVariantType Type;
    union {
        uint32_t U32;
        uint64_t U64;
        void* Ptr;
    } Data;
};

struct mfxHDLPair {
    mfxHDL first;
    mfxHDL second;
};

struct mfxExtBuffer {
    uint32_t BufferId;
    uint32_t BufferSz;
};

struct mfxExtCodingOption2 {
    mfxExtBuffer Header;
    uint16_t IntRefType;
    uint16_t IntRefCycleSize;
    int16_t IntRefQPDelta;
    uint32_t MaxFrameSize;
    uint32_t MaxSliceSize;
    uint16_t BitrateLimit;
    uint16_t MBBRC;
    uint16_t ExtBRC;
    uint16_t LookAheadDepth;
    uint16_t Trellis;
    uint16_t RepeatPPS;
    uint16_t BRefType;
    uint16_t AdaptiveI;
    uint16_t AdaptiveB;
    uint16_t LookAheadDS;
    uint16_t NumMbPerSlice;
    uint16_t SkipFrame;
    uint8_t MinQPI;
    uint8_t MaxQPI;
    uint8_t MinQPP;
    uint8_t MaxQPP;
    uint8_t MinQPB;
    uint8_t MaxQPB;
    uint16_t FixedFrameRate;
    uint16_t DisableDeblockingIdc;
    uint16_t DisableVUI;
    uint16_t BufferingPeriodSEI;
    uint16_t EnableMAD;
    uint16_t UseRawRef;
    uint16_t reserved[8];
};

struct mfxExtCodingOption3 {
    mfxExtBuffer Header;
    uint16_t NumSliceI;
    uint16_t NumSliceP;
    uint16_t NumSliceB;
    uint16_t WinBRCMaxAvgKbps;
    uint16_t WinBRCSize;
    uint16_t QVBRQuality;
    uint16_t EnableMBQP;
    uint16_t IntRefCycleDist;
    uint16_t DirectBiasAdjustment;
    uint16_t GlobalMotionBiasAdjustment;
    uint16_t MVCostScalingFactor;
    uint16_t MBDisableSkipMap;
    uint16_t WeightedPred;
    uint16_t WeightedBiPred;
    uint16_t AspectRatioInfoPresent;
    uint16_t OverscanInfoPresent;
    uint16_t OverscanAppropriate;
    uint16_t TimingInfoPresent;
    uint16_t BitstreamRestriction;
    uint16_t LowDelayHrd;
    uint16_t MotionVectorsOverPicBoundaries;
    uint16_t EnableNalUnitType;
    uint16_t ScenarioInfo;
    uint16_t ContentInfo;
    uint16_t PRefType;
    uint16_t FadeDetection;
    uint16_t GPB;
    uint16_t MaxFrameSizeI;
    uint16_t MaxFrameSizeP;
    uint16_t EnableQPOffset;
    int16_t QPOffset[8];
    uint16_t NumRefActiveP[8];
    uint16_t NumRefActiveBL0[8];
    uint16_t NumRefActiveBL1[8];
    uint16_t TransformSkip;
    uint16_t TargetChromaFormatPlus1;
    uint16_t TargetBitDepthLuma;
    uint16_t TargetBitDepthChroma;
    uint16_t BRCPanicMode;
    uint16_t LowDelayBRC;
    uint16_t EnableMBForceIntra;
    uint16_t AdaptiveMaxFrameSize;
    uint16_t RepartitionCheckEnable;
    uint16_t EncodedUnitsInfo;
    uint16_t EnableNalUnitType2;
    uint16_t ExtBrcAdaptiveLTR;
    uint16_t reserved[32];
};

struct mfxFrameId {
    uint16_t TemporalId;
    uint16_t PriorityId;
    uint16_t DependencyId;
};

struct mfxFrameInfo {
    uint32_t reserved[4];
    uint16_t ChannelId;
    uint16_t BitDepthLuma;
    uint16_t BitDepthChroma;
    uint16_t Shift;
    mfxFrameId FrameId;
    uint32_t FourCC;
    uint16_t Width;
    uint16_t Height;
    uint16_t CropX;
    uint16_t CropY;
    uint16_t CropW;
    uint16_t CropH;
    uint32_t FrameRateExtN;
    uint32_t FrameRateExtD;
    uint16_t reserved3;
    uint16_t AspectRatioW;
    uint16_t AspectRatioH;
    uint16_t PicStruct;
    uint16_t ChromaFormat;
    uint16_t reserved2;
};

struct mfxInfoMFX {
    uint32_t reserved[7];
    uint16_t LowPower;
    uint16_t BRCParamMultiplier;
    mfxFrameInfo FrameInfo;
    uint32_t CodecId;
    uint16_t CodecProfile;
    uint16_t CodecLevel;
    uint16_t NumThread;
    uint16_t TargetUsage;
    uint16_t GopPicSize;
    uint16_t GopRefDist;
    uint16_t GopOptFlag;
    uint16_t IdrInterval;
    uint16_t RateControlMethod;
    uint16_t InitialDelayInKB;
    uint16_t BufferSizeInKB;
    uint16_t TargetKbps;
    uint16_t MaxKbps;
    uint16_t NumSlice;
    uint16_t NumRefFrame;
    uint16_t EncodedOrder;
    uint16_t reserved2[8];
};

struct mfxInfoVPP {
    uint32_t reserved[8];
    mfxFrameInfo In;
    mfxFrameInfo Out;
};

struct mfxVideoParam {
    uint32_t AllocId;
    uint32_t reserved[2];
    uint16_t reserved3;
    uint16_t AsyncDepth;
    union {
        mfxInfoMFX mfx;
        mfxInfoVPP vpp;
    };
    uint16_t Protected;
    uint16_t IOPattern;
    mfxExtBuffer** ExtParam;
    uint16_t NumExtParam;
    uint16_t reserved2;
};

static_assert(sizeof(mfxFrameId) == 6, "oneVPL mfxFrameId ABI size mismatch");
static_assert(sizeof(mfxFrameInfo) == 68, "oneVPL mfxFrameInfo ABI size mismatch");
static_assert(offsetof(mfxFrameInfo, FourCC) == 32, "oneVPL mfxFrameInfo::FourCC ABI offset mismatch");
static_assert(sizeof(mfxInfoVPP) == 168, "oneVPL mfxInfoVPP ABI size mismatch");
static_assert(offsetof(mfxVideoParam, mfx) == 16, "oneVPL mfxVideoParam::mfx ABI offset mismatch");
static_assert(offsetof(mfxVideoParam, IOPattern) == 186, "oneVPL mfxVideoParam::IOPattern ABI offset mismatch");
static_assert(offsetof(mfxVideoParam, ExtParam) == 192, "oneVPL mfxVideoParam::ExtParam ABI offset mismatch");
static_assert(sizeof(mfxVideoParam) == 208, "oneVPL mfxVideoParam ABI size mismatch");

struct mfxFrameData {
    mfxExtBuffer** ExtParam;
    uint16_t NumExtParam;
    uint16_t reserved[9];
    uint16_t MemType;
    uint16_t PitchHigh;
    uint64_t TimeStamp;
    uint32_t FrameOrder;
    uint16_t Locked;
    uint16_t Pitch;
    uint8_t* Y;
    uint8_t* UV;
    uint8_t* V;
    uint8_t* A;
    mfxMemId MemId;
    uint16_t Corrupted;
    uint16_t DataFlag;
};

struct mfxFrameSurface1 {
    uint32_t reserved[4];
    mfxFrameInfo Info;
    mfxFrameData Data;
};

struct mfxFrameAllocRequest {
    uint32_t AllocId;
    uint32_t reserved[3];
    mfxFrameInfo Info;
    uint16_t Type;
    uint16_t NumFrameMin;
    uint16_t NumFrameSuggested;
    uint16_t reserved2;
};

struct mfxFrameAllocResponse {
    uint32_t AllocId;
    uint32_t reserved[3];
    mfxMemId* mids;
    uint16_t NumFrameActual;
    uint16_t reserved2;
};

struct mfxFrameAllocator {
    uint32_t reserved[4];
    mfxHDL pthis;
    mfxStatus(__cdecl* Alloc)(mfxHDL pthis, mfxFrameAllocRequest* request, mfxFrameAllocResponse* response);
    mfxStatus(__cdecl* Lock)(mfxHDL pthis, mfxMemId mid, mfxFrameData* ptr);
    mfxStatus(__cdecl* Unlock)(mfxHDL pthis, mfxMemId mid, mfxFrameData* ptr);
    mfxStatus(__cdecl* GetHDL)(mfxHDL pthis, mfxMemId mid, mfxHDL* handle);
    mfxStatus(__cdecl* Free)(mfxHDL pthis, mfxFrameAllocResponse* response);
};

struct mfxBitstream {
    uint32_t reserved[6];
    int64_t DecodeTimeStamp;
    uint64_t TimeStamp;
    uint8_t* Data;
    uint32_t DataOffset;
    uint32_t DataLength;
    uint32_t MaxLength;
    uint16_t PicStruct;
    uint16_t FrameType;
    uint16_t DataFlag;
    uint16_t reserved2;
};

struct mfxEncodeCtrl {
    mfxExtBuffer** ExtParam;
    uint16_t NumExtParam;
    uint16_t HeaderReserved;
    uint16_t QP;
    uint16_t FrameType;
    uint16_t SkipFrame;
    uint16_t reserved[5];
};

struct ZbVplD3d11Mid {
    ID3D11Texture2D* texture = nullptr;
    uintptr_t subresource = 0;
    bool owned_by_allocator = false;
};

using PfnMfxLoad = mfxLoader(__cdecl*)();
using PfnMfxUnload = void(__cdecl*)(mfxLoader);
using PfnMfxCreateConfig = mfxConfig(__cdecl*)(mfxLoader);
using PfnMfxSetConfigFilterProperty = mfxStatus(__cdecl*)(mfxConfig, const uint8_t*, mfxVariant);
using PfnMfxCreateSession = mfxStatus(__cdecl*)(mfxLoader, uint32_t, mfxSession*);
using PfnMfxClose = mfxStatus(__cdecl*)(mfxSession);
using PfnMfxVideoCoreSetHandle = mfxStatus(__cdecl*)(mfxSession, uint32_t, mfxHDL);
using PfnMfxVideoCoreSetFrameAllocator = mfxStatus(__cdecl*)(mfxSession, mfxFrameAllocator*);
using PfnMfxVideoCoreSyncOperation = mfxStatus(__cdecl*)(mfxSession, mfxSyncPoint, uint32_t);
using PfnMfxVideoEncodeInit = mfxStatus(__cdecl*)(mfxSession, mfxVideoParam*);
using PfnMfxVideoEncodeReset = mfxStatus(__cdecl*)(mfxSession, mfxVideoParam*);
using PfnMfxVideoEncodeClose = mfxStatus(__cdecl*)(mfxSession);
using PfnMfxVideoEncodeFrameAsync =
    mfxStatus(__cdecl*)(mfxSession, mfxEncodeCtrl*, mfxFrameSurface1*, mfxBitstream*, mfxSyncPoint*);

// ============================================================================
// Shared Helpers (Annex-B Slice Splitting + Registered Texture Cache)
// ============================================================================

constexpr uint32_t kRegCacheSize = 8;
constexpr uint32_t kMaxSlicesPerFrame = 32;

struct NvEncRegisteredEntry {
    void* key_id = nullptr;
    ZbComPtr<ID3D11Texture2D> owned_shared_tex;
    ZbComPtr<IDXGIKeyedMutex> owned_keyed_mutex;
    NV_ENC_REGISTERED_PTR registered = nullptr;
    NV_ENC_BUFFER_FORMAT format = NV_ENC_BUFFER_FORMAT_UNDEFINED;
    uint32_t width = 0;
    uint32_t height = 0;
};

struct SliceSpan {
    uint32_t offset;
    uint32_t length;
};

bool FindAnnexBStartCode(const uint8_t* data, size_t len, size_t pos, size_t& sc_len) noexcept {
    if (pos + 3 <= len && data[pos] == 0x00 && data[pos + 1] == 0x00 && data[pos + 2] == 0x01) {
        sc_len = 3;
        return true;
    }
    if (pos + 4 <= len && data[pos] == 0x00 && data[pos + 1] == 0x00 && data[pos + 2] == 0x00 &&
        data[pos + 3] == 0x01) {
        sc_len = 4;
        return true;
    }
    return false;
}

bool IsParamSetNal(uint8_t codec, uint8_t first_byte) noexcept {
    if (codec == ZB_WIN_CODEC_H264) {
        const uint8_t nal_type = first_byte & 0x1Fu;
        return nal_type == 7 || nal_type == 8 || nal_type == 6;  // SPS / PPS / SEI
    }
    if (codec == ZB_WIN_CODEC_HEVC) {
        const uint8_t nal_type = (first_byte >> 1) & 0x3Fu;
        return nal_type >= 32 && nal_type <= 35;  // VPS / SPS / PPS / AUD
    }
    return false;
}

void EmitAnnexBSlices(
    uint8_t codec,
    const uint8_t* data,
    size_t len,
    uint64_t frame_id,
    bool is_idr,
    bool is_gdr,
    uint64_t encode_done_us,
    ZbWinEncodedSliceCallback cb,
    void* user_ctx
) noexcept {
    if (cb == nullptr || data == nullptr || len == 0) {
        return;
    }

    std::array<SliceSpan, kMaxSlicesPerFrame> slices{};
    uint16_t slice_count = 0;
    uint32_t current_start = 0;
    bool have_slice_vcl = false;

    size_t pos = 0;
    while (pos < len) {
        size_t sc_len = 0;
        if (!FindAnnexBStartCode(data, len, pos, sc_len)) {
            ++pos;
            continue;
        }
        const size_t nal_hdr_pos = pos + sc_len;
        if (nal_hdr_pos >= len) {
            break;
        }
        const bool is_param = IsParamSetNal(codec, data[nal_hdr_pos]);
        if (have_slice_vcl && !is_param && slice_count + 1 < kMaxSlicesPerFrame) {
            slices[slice_count++] = SliceSpan{
                current_start,
                static_cast<uint32_t>(pos - current_start),
            };
            current_start = static_cast<uint32_t>(pos);
            have_slice_vcl = false;
        }
        if (!is_param) {
            have_slice_vcl = true;
        }
        pos = nal_hdr_pos + 1;
    }

    if (current_start < len && slice_count < kMaxSlicesPerFrame) {
        slices[slice_count++] = SliceSpan{
            current_start,
            static_cast<uint32_t>(len - current_start),
        };
    }

    if (slice_count == 0) {
        cb(user_ctx, frame_id, 0, 1, is_idr, is_gdr, data, len, encode_done_us);
        return;
    }

    for (uint16_t i = 0; i < slice_count; ++i) {
        cb(
            user_ctx,
            frame_id,
            i,
            slice_count,
            is_idr,
            is_gdr,
            data + slices[i].offset,
            slices[i].length,
            encode_done_us);
    }
}

NV_ENC_BUFFER_FORMAT MapZbFormatToNvEnc(uint8_t zb_fmt) noexcept {
    switch (zb_fmt) {
        case zb::win::av::kPixFmtNv12:
            return NV_ENC_BUFFER_FORMAT_NV12;
        case zb::win::av::kPixFmtP010:
            return NV_ENC_BUFFER_FORMAT_YUV420_10BIT;
        case zb::win::av::kPixFmtYuv444:
            return NV_ENC_BUFFER_FORMAT_YUV444;
        case zb::win::av::kPixFmtRgb10A2:
            return NV_ENC_BUFFER_FORMAT_ABGR10;
        case zb::win::av::kPixFmtRgba8:
            return NV_ENC_BUFFER_FORMAT_ABGR;
        case zb::win::av::kPixFmtBgra8:
        default:
            return NV_ENC_BUFFER_FORMAT_ARGB;
    }
}

GUID MapCodecToNvEncGuid(uint8_t codec) noexcept {
    switch (codec) {
        case ZB_WIN_CODEC_H264:
            return kNvEncCodecH264Guid;
        case ZB_WIN_CODEC_AV1:
            return kNvEncCodecAv1Guid;
        case ZB_WIN_CODEC_HEVC:
        default:
            return kNvEncCodecHevcGuid;
    }
}

// ============================================================================
// Encoder Context (Strict Ladder: NVENC -> AMF -> Intel oneVPL -> HW MFT)
// ============================================================================

struct ZbWinEncoderContext {
    ZbComScope com_scope{COINIT_MULTITHREADED};
    ZbWinEncoderConfig config{};
    ZbWinBackend backend = ZB_WIN_BACKEND_NVENC;

    // D3D11 device owned by the encoder
    ZbComPtr<ID3D11Device> device;
    ZbComPtr<ID3D11DeviceContext> context;
    uint64_t adapter_luid = 0;

    // Shared GPU color conversion resources (BGRA/RGBA -> NV12/P010 without CPU readback)
    ZbComPtr<ID3D11Texture2D> gpu_yuv_tex;
    ZbComPtr<ID3D11VideoDevice> gpu_video_dev;
    ZbComPtr<ID3D11VideoContext> gpu_video_ctx;
    ZbComPtr<ID3D11VideoProcessorEnumerator> gpu_vp_enum;
    ZbComPtr<ID3D11VideoProcessor> gpu_vp;

    // NVENC state
    HMODULE nvenc_dll = nullptr;
    NV_ENCODE_API_FUNCTION_LIST nv_fn{};
    void* nv_encoder = nullptr;
    NV_ENC_INITIALIZE_PARAMS nv_init{};
    NV_ENC_CONFIG nv_cfg{};
    NV_ENC_OUTPUT_PTR nv_bitstream = nullptr;
    HANDLE nv_async_event = nullptr;
    bool nv_async_enabled = false;
    std::array<NvEncRegisteredEntry, kRegCacheSize> reg_cache{};
    uint32_t reg_evict_idx = 0;

    // AMD AMF state (amfrt64.dll dynamic delayed load)
    HMODULE amf_dll = nullptr;
    AMFFactory* amf_factory = nullptr;
    AMFContext* amf_context = nullptr;
    AMFComponent* amf_encoder = nullptr;

    // Intel oneVPL state (libvpl.dll dynamic delayed load)
    HMODULE vpl_dll = nullptr;
    PfnMfxLoad vpl_load = nullptr;
    PfnMfxUnload vpl_unload = nullptr;
    PfnMfxCreateConfig vpl_create_cfg = nullptr;
    PfnMfxSetConfigFilterProperty vpl_set_cfg_prop = nullptr;
    PfnMfxCreateSession vpl_create_session = nullptr;
    PfnMfxClose vpl_close = nullptr;
    PfnMfxVideoCoreSetHandle vpl_set_handle = nullptr;
    PfnMfxVideoCoreSetFrameAllocator vpl_set_allocator = nullptr;
    PfnMfxVideoCoreSyncOperation vpl_sync_op = nullptr;
    PfnMfxVideoEncodeInit vpl_enc_init = nullptr;
    PfnMfxVideoEncodeReset vpl_enc_reset = nullptr;
    PfnMfxVideoEncodeClose vpl_enc_close = nullptr;
    PfnMfxVideoEncodeFrameAsync vpl_enc_async = nullptr;
    mfxLoader vpl_loader = nullptr;
    mfxSession vpl_session = nullptr;
    mfxFrameAllocator vpl_allocator{};
    mfxVideoParam vpl_param{};
    mfxExtCodingOption2 vpl_ext_co2{};
    mfxExtCodingOption3 vpl_ext_co3{};
    mfxExtBuffer* vpl_ext_ptrs[2] = {};
    uint8_t* vpl_bitstream_mem = nullptr;
    uint32_t vpl_bitstream_cap = 0;

    // MediaFoundation MFT fallback state
    HMODULE mfplat_dll = nullptr;
    PfnMfStartup mf_startup = nullptr;
    PfnMfShutdown mf_shutdown = nullptr;
    PfnMftEnumEx mf_enum_ex = nullptr;
    PfnMfCreateDxgiDeviceManager mf_create_dxgi_mgr = nullptr;
    PfnMfCreateMediaType mf_create_media_type = nullptr;
    PfnMfCreateSample mf_create_sample = nullptr;
    PfnMfCreateMemoryBuffer mf_create_memory_buffer = nullptr;
    PfnMfCreateDxgiSurfaceBuffer mf_create_dxgi_buf = nullptr;
    bool mf_started = false;
    uint32_t mf_reset_token = 0;
    ZbComPtr<IMFDXGIDeviceManager> mf_dxgi_mgr;
    ZbComPtr<IMFTransform> mf_transform;
    ZbComPtr<ICodecAPI> mf_codec_api;
    ZbComPtr<ID3D11Texture2D> mf_nv12_tex;
    ZbComPtr<ID3D11VideoDevice> mf_video_dev;
    ZbComPtr<ID3D11VideoContext> mf_video_ctx;
    ZbComPtr<ID3D11VideoProcessorEnumerator> mf_vp_enum;
    ZbComPtr<ID3D11VideoProcessor> mf_vp;

    uint64_t encode_seq = 0;
    bool force_next_idr = false;

    ~ZbWinEncoderContext() noexcept { ShutdownAll(); }

    bool IsDeviceRemovedOrReset() const noexcept {
        if (!device) {
            return true;
        }
        const HRESULT reason = device->GetDeviceRemovedReason();
        return FAILED(reason);
    }

    void ShutdownGpuColorConvert() noexcept {
        gpu_vp.Reset();
        gpu_vp_enum.Reset();
        gpu_video_ctx.Reset();
        gpu_video_dev.Reset();
        gpu_yuv_tex.Reset();
    }

    bool InitGpuColorConvert(uint32_t width, uint32_t height, bool is_10bit) noexcept {
        ShutdownGpuColorConvert();
        if (!device || !context) {
            return false;
        }
        D3D11_TEXTURE2D_DESC desc{};
        desc.Width = width;
        desc.Height = height;
        desc.MipLevels = 1;
        desc.ArraySize = 1;
        desc.Format = is_10bit ? DXGI_FORMAT_P010 : DXGI_FORMAT_NV12;
        desc.SampleDesc.Count = 1;
        desc.Usage = D3D11_USAGE_DEFAULT;
        desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        if (FAILED(device->CreateTexture2D(&desc, nullptr, gpu_yuv_tex.Put()))) {
            return false;
        }
        if (SUCCEEDED(device->QueryInterface(IID_PPV_ARGS(gpu_video_dev.Put()))) &&
            SUCCEEDED(context->QueryInterface(IID_PPV_ARGS(gpu_video_ctx.Put())))) {
            D3D11_VIDEO_PROCESSOR_CONTENT_DESC vp_desc{};
            vp_desc.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
            vp_desc.InputWidth = width;
            vp_desc.InputHeight = height;
            vp_desc.OutputWidth = width;
            vp_desc.OutputHeight = height;
            vp_desc.Usage = D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;
            if (SUCCEEDED(gpu_video_dev->CreateVideoProcessorEnumerator(&vp_desc, gpu_vp_enum.Put()))) {
                (void)gpu_video_dev->CreateVideoProcessor(gpu_vp_enum.Get(), 0, gpu_vp.Put());
            }
        }
        return true;
    }

    ID3D11Texture2D* EnsureGpuYuvSurface(ID3D11Texture2D* src_tex, uint32_t subresource_index, uint8_t src_pix_fmt) noexcept {
        const uint8_t desired = (config.enable_10bit || config.pixel_format == zb::win::av::kPixFmtP010)
                                    ? zb::win::av::kPixFmtP010
                                    : zb::win::av::kPixFmtNv12;
        if (src_pix_fmt == desired) {
            return src_tex;
        }
        if (!gpu_vp || !gpu_video_dev || !gpu_video_ctx || !gpu_yuv_tex) {
            return src_tex;
        }
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC ivd{};
        ivd.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
        ivd.Texture2D.ArraySlice = subresource_index;
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC ovd{};
        ovd.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;

        ZbComPtr<ID3D11VideoProcessorInputView> iv;
        ZbComPtr<ID3D11VideoProcessorOutputView> ov;
        if (SUCCEEDED(gpu_video_dev->CreateVideoProcessorInputView(src_tex, gpu_vp_enum.Get(), &ivd, iv.Put())) &&
            SUCCEEDED(gpu_video_dev->CreateVideoProcessorOutputView(gpu_yuv_tex.Get(), gpu_vp_enum.Get(), &ovd, ov.Put()))) {
            D3D11_VIDEO_PROCESSOR_STREAM stream{};
            stream.Enable = TRUE;
            stream.pInputSurface = iv.Get();
            if (SUCCEEDED(gpu_video_ctx->VideoProcessorBlt(gpu_vp.Get(), ov.Get(), 0, 1, &stream))) {
                return gpu_yuv_tex.Get();
            }
        }
        return src_tex;
    }

    void ShutdownAmf() noexcept {
        if (amf_encoder != nullptr) {
            (void)amf_encoder->Terminate();
            (void)amf_encoder->Release();
            amf_encoder = nullptr;
        }
        if (amf_context != nullptr) {
            (void)amf_context->Terminate();
            (void)amf_context->Release();
            amf_context = nullptr;
        }
        amf_factory = nullptr;
        if (amf_dll != nullptr) {
            FreeLibrary(amf_dll);
            amf_dll = nullptr;
        }
    }

    void ShutdownIntelVpl() noexcept {
        if (vpl_session != nullptr) {
            if (vpl_enc_close != nullptr) {
                (void)vpl_enc_close(vpl_session);
            }
            if (vpl_close != nullptr) {
                (void)vpl_close(vpl_session);
            }
            vpl_session = nullptr;
        }
        if (vpl_loader != nullptr && vpl_unload != nullptr) {
            vpl_unload(vpl_loader);
            vpl_loader = nullptr;
        }
        if (vpl_bitstream_mem != nullptr) {
            delete[] vpl_bitstream_mem;
            vpl_bitstream_mem = nullptr;
            vpl_bitstream_cap = 0;
        }
        if (vpl_dll != nullptr) {
            FreeLibrary(vpl_dll);
            vpl_dll = nullptr;
        }
    }

    void ShutdownNvEnc() noexcept {
        if (nv_encoder != nullptr) {
            for (auto& entry : reg_cache) {
                if (entry.registered != nullptr && nv_fn.nvEncUnregisterResource != nullptr) {
                    (void)nv_fn.nvEncUnregisterResource(nv_encoder, entry.registered);
                }
                entry.registered = nullptr;
                entry.key_id = nullptr;
                entry.owned_keyed_mutex.Reset();
                entry.owned_shared_tex.Reset();
            }
            if (nv_async_event != nullptr && nv_fn.nvEncUnregisterAsyncEvent != nullptr) {
                NV_ENC_EVENT_PARAMS ev{};
                ev.version = NvEncStructVersion(1);
                ev.completionEvent = nv_async_event;
                (void)nv_fn.nvEncUnregisterAsyncEvent(nv_encoder, &ev);
            }
            if (nv_bitstream != nullptr && nv_fn.nvEncDestroyBitstreamBuffer != nullptr) {
                (void)nv_fn.nvEncDestroyBitstreamBuffer(nv_encoder, nv_bitstream);
                nv_bitstream = nullptr;
            }
            if (nv_fn.nvEncDestroyEncoder != nullptr) {
                (void)nv_fn.nvEncDestroyEncoder(nv_encoder);
            }
            nv_encoder = nullptr;
        }
        if (nv_async_event != nullptr) {
            CloseHandle(nv_async_event);
            nv_async_event = nullptr;
        }
        nv_async_enabled = false;
        if (nvenc_dll != nullptr) {
            FreeLibrary(nvenc_dll);
            nvenc_dll = nullptr;
        }
    }

    void ShutdownMft() noexcept {
        mf_vp.Reset();
        mf_vp_enum.Reset();
        mf_video_ctx.Reset();
        mf_video_dev.Reset();
        mf_nv12_tex.Reset();
        mf_codec_api.Reset();
        mf_transform.Reset();
        mf_dxgi_mgr.Reset();
        if (mf_started && mf_shutdown != nullptr) {
            (void)mf_shutdown();
            mf_started = false;
        }
        if (mfplat_dll != nullptr) {
            FreeLibrary(mfplat_dll);
            mfplat_dll = nullptr;
        }
    }

    static mfxStatus __cdecl VplAllocAlloc(
        mfxHDL pthis,
        mfxFrameAllocRequest* request,
        mfxFrameAllocResponse* response
    ) noexcept {
        auto* self = static_cast<ZbWinEncoderContext*>(pthis);
        if (self == nullptr || !self->device || request == nullptr || response == nullptr) {
            return MFX_ERR_MEMORY_ALLOC;
        }
        std::memset(response, 0, sizeof(*response));
        const uint16_t count = std::max<uint16_t>(1u, request->NumFrameSuggested);
        auto** mids = new (std::nothrow) mfxMemId[count];
        if (mids == nullptr) {
            return MFX_ERR_MEMORY_ALLOC;
        }
        D3D11_TEXTURE2D_DESC desc{};
        desc.Width = request->Info.Width;
        desc.Height = request->Info.Height;
        desc.MipLevels = 1;
        desc.ArraySize = 1;
        desc.Format = (request->Info.FourCC == MFX_FOURCC_P010) ? DXGI_FORMAT_P010 : DXGI_FORMAT_NV12;
        desc.SampleDesc.Count = 1;
        desc.Usage = D3D11_USAGE_DEFAULT;
        desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;

        for (uint16_t i = 0; i < count; ++i) {
            ID3D11Texture2D* tex = nullptr;
            if (FAILED(self->device->CreateTexture2D(&desc, nullptr, &tex)) || tex == nullptr) {
                for (uint16_t j = 0; j < i; ++j) {
                    auto* m = static_cast<ZbVplD3d11Mid*>(mids[j]);
                    if (m->texture != nullptr) {
                        m->texture->Release();
                    }
                    delete m;
                }
                delete[] mids;
                return MFX_ERR_MEMORY_ALLOC;
            }
            auto* mid = new (std::nothrow) ZbVplD3d11Mid{tex, 0u, true};
            if (mid == nullptr) {
                tex->Release();
                for (uint16_t j = 0; j < i; ++j) {
                    auto* m = static_cast<ZbVplD3d11Mid*>(mids[j]);
                    if (m->texture != nullptr) {
                        m->texture->Release();
                    }
                    delete m;
                }
                delete[] mids;
                return MFX_ERR_MEMORY_ALLOC;
            }
            mids[i] = static_cast<mfxMemId>(mid);
        }
        response->mids = mids;
        response->NumFrameActual = count;
        return MFX_ERR_NONE;
    }

    static mfxStatus __cdecl VplAllocLock(mfxHDL, mfxMemId, mfxFrameData*) noexcept {
        // Zero-copy GPU invariant: CPU lock/readback is strictly prohibited.
        return MFX_ERR_UNSUPPORTED;
    }

    static mfxStatus __cdecl VplAllocUnlock(mfxHDL, mfxMemId, mfxFrameData*) noexcept {
        return MFX_ERR_NONE;
    }

    static mfxStatus __cdecl VplAllocGetHdl(mfxHDL, mfxMemId mid, mfxHDL* handle) noexcept {
        if (mid == nullptr || handle == nullptr) {
            return MFX_ERR_UNSUPPORTED;
        }
        const auto* d3d_mid = static_cast<const ZbVplD3d11Mid*>(mid);
        auto* pair = reinterpret_cast<mfxHDLPair*>(handle);
        pair->first = static_cast<mfxHDL>(d3d_mid->texture);
        pair->second = reinterpret_cast<mfxHDL>(d3d_mid->subresource);
        return MFX_ERR_NONE;
    }

    static mfxStatus __cdecl VplAllocFree(mfxHDL, mfxFrameAllocResponse* response) noexcept {
        if (response == nullptr || response->mids == nullptr) {
            return MFX_ERR_NONE;
        }
        for (uint16_t i = 0; i < response->NumFrameActual; ++i) {
            auto* m = static_cast<ZbVplD3d11Mid*>(response->mids[i]);
            if (m != nullptr) {
                if (m->owned_by_allocator && m->texture != nullptr) {
                    m->texture->Release();
                }
                delete m;
            }
        }
        delete[] response->mids;
        response->mids = nullptr;
        response->NumFrameActual = 0;
        return MFX_ERR_NONE;
    }

    void ShutdownAll() noexcept {
        ShutdownNvEnc();
        ShutdownAmf();
        ShutdownIntelVpl();
        ShutdownMft();
        ShutdownGpuColorConvert();
        context.Reset();
        device.Reset();
        backend = ZB_WIN_BACKEND_SOFTWARE;
        force_next_idr = false;
    }

    HRESULT CreateD3D11DeviceForVendor(UINT preferred_vendor_id, bool require_exact_vendor = false) noexcept {
        ShutdownGpuColorConvert();
        context.Reset();
        device.Reset();

        ZbComPtr<IDXGIFactory1> factory;
        HRESULT hr = CreateDXGIFactory1(IID_PPV_ARGS(factory.Put()));
        if (FAILED(hr)) {
            return hr;
        }

        ZbComPtr<IDXGIAdapter1> chosen;
        ZbComPtr<IDXGIAdapter1> first_hw;
        ZbComPtr<IDXGIAdapter1> cand;
        for (UINT i = 0; factory->EnumAdapters1(i, cand.Put()) != DXGI_ERROR_NOT_FOUND; ++i) {
            DXGI_ADAPTER_DESC1 desc{};
            if (SUCCEEDED(cand->GetDesc1(&desc)) && !(desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE)) {
                if (!first_hw) {
                    first_hw.Reset(cand.Get());
                    first_hw->AddRef();
                }
                if (preferred_vendor_id != 0 && desc.VendorId == preferred_vendor_id) {
                    chosen = std::move(cand);
                    break;
                }
            }
            cand.Reset();
        }
        if (!chosen && !require_exact_vendor) {
            chosen = std::move(first_hw);
        }
        if (!chosen) {
            return DXGI_ERROR_NOT_FOUND;
        }

        DXGI_ADAPTER_DESC1 adesc{};
        if (SUCCEEDED(chosen->GetDesc1(&adesc))) {
            adapter_luid = ZbPackLuid(adesc.AdapterLuid);
        }

        static constexpr D3D_FEATURE_LEVEL kLevels[] = {
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
        };
        D3D_FEATURE_LEVEL lvl = D3D_FEATURE_LEVEL_11_0;
        hr = D3D11CreateDevice(
            chosen.Get(),
            D3D_DRIVER_TYPE_UNKNOWN,
            nullptr,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            kLevels,
            2,
            D3D11_SDK_VERSION,
            device.Put(),
            &lvl,
            context.Put());
        if (FAILED(hr)) {
            return hr;
        }

        ZbComPtr<ID3D11Multithread> mt;
        if (SUCCEEDED(device->QueryInterface(IID_PPV_ARGS(mt.Put())))) {
            mt->SetMultithreadProtected(TRUE);
        }
        return S_OK;
    }

    bool nv_split_encode_active = false;

    void PopulateNvEncConfig(
        const ZbWinEncoderConfig& cfg,
        bool async_mode,
        bool try_split_encode = false
    ) noexcept {
        std::memset(&nv_init, 0, sizeof(nv_init));
        std::memset(&nv_cfg, 0, sizeof(nv_cfg));

        const GUID codec_guid = MapCodecToNvEncGuid(cfg.codec);
        const GUID preset_guid = kNvEncPresetP1Guid;

        NV_ENC_PRESET_CONFIG preset_cfg{};
        preset_cfg.version = NvEncStructVersion(4);
        preset_cfg.presetCfg.version = NvEncStructVersion(7);
        if (nv_fn.nvEncGetEncodePresetConfigEx != nullptr) {
            if (nv_fn.nvEncGetEncodePresetConfigEx(
                    nv_encoder,
                    codec_guid,
                    preset_guid,
                    NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY,
                    &preset_cfg) == NV_ENC_SUCCESS) {
                nv_cfg = preset_cfg.presetCfg;
            }
        }

        nv_cfg.version = NvEncStructVersion(7);
        nv_cfg.frameIntervalP = 1;  // Strictly 0 B-frames
        nv_cfg.gopLength = kNvEncInfiniteGopLength;

        const uint32_t fps = std::max(1u, cfg.fps);
        const uint32_t avg_bps = std::max(500u, cfg.bitrate_kbps) * 1000u;
        const uint32_t max_bps = std::max(cfg.bitrate_kbps, cfg.max_bitrate_kbps) * 1000u;
        const bool is_4k_high_refresh = (cfg.width >= 3840u || cfg.height >= 2160u) && fps >= 120u;
        const bool is_ultra_fps = fps >= 200u;

        nv_cfg.rcParams.version = NvEncStructVersion(1);
        nv_cfg.rcParams.rateControlMode =
            (max_bps > avg_bps) ? NV_ENC_PARAMS_RC_VBR : NV_ENC_PARAMS_RC_CBR;
        nv_cfg.rcParams.averageBitRate = avg_bps;
        nv_cfg.rcParams.maxBitRate = max_bps;
        nv_cfg.rcParams.vbvBufferSize = std::max(avg_bps / fps, 16384u);
        nv_cfg.rcParams.vbvInitialDelay = nv_cfg.rcParams.vbvBufferSize;
        nv_cfg.rcParams.enableLookahead = 0;
        nv_cfg.rcParams.lookaheadDepth = 0;
        nv_cfg.rcParams.zeroReorderDelay = 1;
        nv_cfg.rcParams.lowDelayKeyFrameScale = 1;

        const uint32_t default_slices = (cfg.width >= 3840u || cfg.height >= 2160u) ? 8u : 4u;
        const uint32_t slices = std::max<uint32_t>(1u, cfg.slice_count ? cfg.slice_count : default_slices);
        const uint32_t ir_cnt = std::max<uint32_t>(1u, cfg.intra_refresh_frames ? cfg.intra_refresh_frames : 10u);
        const uint32_t ir_period = fps * 2u;
        const uint32_t chroma = (cfg.pixel_format == zb::win::av::kPixFmtYuv444) ? 3u : 1u;
        const uint32_t bit_depth_m8 = (cfg.enable_10bit || cfg.pixel_format == zb::win::av::kPixFmtP010) ? 2u : 0u;

        if (cfg.codec == ZB_WIN_CODEC_H264) {
            auto& h = nv_cfg.encodeCodecConfig.h264Config;
            // NVENC H.264 levels: 52 = L5.2 (1080p@240), 62 = L6.2 (4K@144).
            h.level = is_4k_high_refresh ? 62u : (is_ultra_fps ? 52u : 0u);
            h.idrPeriod = kNvEncInfiniteGopLength;
            h.repeatSPSPPS = 1;
            h.enableFillerDataInsertion = 0;
            h.sliceMode = 3;
            h.sliceModeData = slices;
            h.enableIntraRefresh = 1;
            h.intraRefreshPeriod = ir_period;
            h.intraRefreshCnt = ir_cnt;
            h.chromaFormatIDC = chroma;
            h.enableLTR = cfg.enable_ltr ? 1u : 0u;
            h.ltrNumFrames = cfg.enable_ltr ? 2u : 0u;
            h.maxNumRefFrames = cfg.enable_ltr ? 3u : 1u;
        } else if (cfg.codec == ZB_WIN_CODEC_AV1) {
            auto& a = nv_cfg.encodeCodecConfig.av1Config;
            a.idrPeriod = kNvEncInfiniteGopLength;
            a.repeatSeqHdr = 1;
            a.enableIntraRefresh = 1;
            a.intraRefreshPeriod = ir_period;
            a.intraRefreshCnt = ir_cnt;
            a.chromaFormatIDC = chroma;
            a.pixelBitDepthMinus8 = bit_depth_m8;
            a.inputPixelBitDepthMinus8 = bit_depth_m8;
            a.maxNumRefFramesInDPB = cfg.enable_ltr ? 3u : 1u;
            a.numTileColumns = (cfg.width >= 3840u) ? 4u : 2u;
            a.numTileRows = std::max(1u, slices / a.numTileColumns);
        } else {
            auto& hevc = nv_cfg.encodeCodecConfig.hevcConfig;
            // NVENC HEVC levels = level * 30: 156 = L5.2 (1080p@240), 180 = L6.0 (4K@144), tier 1 = High.
            if (is_4k_high_refresh) {
                hevc.level = 180u;
                hevc.tier = 1u;
            } else if (is_ultra_fps) {
                hevc.level = 156u;
                hevc.tier = 1u;
            }
            hevc.idrPeriod = kNvEncInfiniteGopLength;
            hevc.repeatSPSPPS = 1;
            hevc.enableFillerDataInsertion = 0;
            hevc.sliceMode = 3;
            hevc.sliceModeData = slices;
            hevc.enableIntraRefresh = 1;
            hevc.intraRefreshPeriod = ir_period;
            hevc.intraRefreshCnt = ir_cnt;
            hevc.chromaFormatIDC = chroma;
            hevc.pixelBitDepthMinus8 = bit_depth_m8;
            hevc.enableLTR = cfg.enable_ltr ? 1u : 0u;
            hevc.ltrNumFrames = cfg.enable_ltr ? 2u : 0u;
            hevc.maxNumRefFramesInDPB = cfg.enable_ltr ? 3u : 1u;
        }

        nv_init.version = NvEncStructVersion(5);
        nv_init.encodeGUID = codec_guid;
        nv_init.presetGUID = preset_guid;
        nv_init.encodeWidth = cfg.width;
        nv_init.encodeHeight = cfg.height;
        nv_init.darWidth = cfg.width;
        nv_init.darHeight = cfg.height;
        nv_init.frameRateNum = fps;
        nv_init.frameRateDen = 1;
        nv_init.enablePTD = 1;
        nv_init.reportSliceOffsets = (slices > 1u && cfg.codec != ZB_WIN_CODEC_AV1) ? 1u : 0u;
        // Ada Lovelace+ dual-NVENC split-frame encoding for 4K@144Hz (NV_ENC_SPLIT_ENCODE_FORCED_2SLICE = 2).
        nv_init.splitEncodeMode = (try_split_encode && is_4k_high_refresh) ? 2u : 0u;
        nv_init.tuningInfo = NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
        nv_init.bufferFormat = MapZbFormatToNvEnc(cfg.pixel_format);
        nv_init.encodeConfig = &nv_cfg;
        nv_init.maxEncodeWidth = cfg.width;
        nv_init.maxEncodeHeight = cfg.height;
        nv_init.enableEncodeAsync = async_mode ? 1u : 0u;
    }

    bool TryInitNvEnc(const ZbWinEncoderConfig& cfg) noexcept {
        // Dynamically load nvEncodeAPI64.dll (compatible with /DELAYLOAD & non-NVIDIA systems).
        nvenc_dll = LoadLibraryW(L"nvEncodeAPI64.dll");
        if (nvenc_dll == nullptr) {
            return false;
        }
        auto create_inst = reinterpret_cast<PfnNvEncodeAPICreateInstance>(
            GetProcAddress(nvenc_dll, "NvEncodeAPICreateInstance"));
        if (create_inst == nullptr) {
            ShutdownNvEnc();
            return false;
        }

        if (FAILED(CreateD3D11DeviceForVendor(0x10DEu, true))) {
            ShutdownNvEnc();
            return false;
        }

        std::memset(&nv_fn, 0, sizeof(nv_fn));
        nv_fn.version = NvEncStructVersion(2);
        if (create_inst(&nv_fn) != NV_ENC_SUCCESS ||
            nv_fn.nvEncOpenEncodeSessionEx == nullptr ||
            nv_fn.nvEncInitializeEncoder == nullptr ||
            nv_fn.nvEncEncodePicture == nullptr ||
            nv_fn.nvEncLockBitstream == nullptr ||
            nv_fn.nvEncUnlockBitstream == nullptr ||
            nv_fn.nvEncRegisterResource == nullptr ||
            nv_fn.nvEncMapInputResource == nullptr ||
            nv_fn.nvEncUnmapInputResource == nullptr) {
            ShutdownNvEnc();
            return false;
        }

        NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS open_params{};
        open_params.version = NvEncStructVersion(1);
        open_params.deviceType = NV_ENC_DEVICE_TYPE_DIRECTX;
        open_params.device = device.Get();
        open_params.apiVersion = kNvEncApiVersion;
        if (nv_fn.nvEncOpenEncodeSessionEx(&open_params, &nv_encoder) != NV_ENC_SUCCESS ||
            nv_encoder == nullptr) {
            ShutdownNvEnc();
            return false;
        }

        nv_split_encode_active = false;
        const bool probe_split = (cfg.width >= 3840u || cfg.height >= 2160u) && cfg.fps >= 120u;
        NVENCSTATUS st = NV_ENC_ERR_GENERIC;
        if (probe_split) {
            PopulateNvEncConfig(cfg, true, true);
            st = nv_fn.nvEncInitializeEncoder(nv_encoder, &nv_init);
            if (st == NV_ENC_SUCCESS) {
                nv_split_encode_active = true;
            }
        }
        if (st != NV_ENC_SUCCESS) {
            PopulateNvEncConfig(cfg, true, false);
            st = nv_fn.nvEncInitializeEncoder(nv_encoder, &nv_init);
        }
        if (st != NV_ENC_SUCCESS) {
            // Fallback to synchronous completion if async event init is rejected by environment
            PopulateNvEncConfig(cfg, false, false);
            st = nv_fn.nvEncInitializeEncoder(nv_encoder, &nv_init);
            if (st != NV_ENC_SUCCESS) {
                ShutdownNvEnc();
                return false;
            }
        }

        if (nv_init.enableEncodeAsync == 1 && nv_fn.nvEncRegisterAsyncEvent != nullptr) {
            nv_async_event = CreateEventW(nullptr, FALSE, FALSE, nullptr);
            if (nv_async_event != nullptr) {
                NV_ENC_EVENT_PARAMS ev{};
                ev.version = NvEncStructVersion(1);
                ev.completionEvent = nv_async_event;
                if (nv_fn.nvEncRegisterAsyncEvent(nv_encoder, &ev) == NV_ENC_SUCCESS) {
                    nv_async_enabled = true;
                }
            }
        }

        NV_ENC_CREATE_BITSTREAM_BUFFER bs{};
        bs.version = NvEncStructVersion(1);
        bs.size = (cfg.width >= 3840u || cfg.height >= 2160u) ? (4u * 1024u * 1024u) : (2u * 1024u * 1024u);
        if (nv_fn.nvEncCreateBitstreamBuffer(nv_encoder, &bs) != NV_ENC_SUCCESS ||
            bs.bitstreamBuffer == nullptr) {
            ShutdownNvEnc();
            return false;
        }
        nv_bitstream = bs.bitstreamBuffer;
        backend = ZB_WIN_BACKEND_NVENC;
        return true;
    }

    bool TryInitAmf(const ZbWinEncoderConfig& cfg) noexcept {
        // Delayed dynamic load of AMD AMF runtime (zero static dependency, /DELAYLOAD compatible).
        amf_dll = LoadLibraryW(L"amfrt64.dll");
        if (amf_dll == nullptr) {
            return false;
        }
        auto amf_init = reinterpret_cast<PfnAmfInit>(GetProcAddress(amf_dll, "AMFInit"));
        if (amf_init == nullptr) {
            ShutdownAmf();
            return false;
        }

        if (FAILED(CreateD3D11DeviceForVendor(0x1002u, true))) {
            ShutdownAmf();
            return false;
        }

        if (amf_init(kAmfFullVersion, &amf_factory) != AMF_OK || amf_factory == nullptr) {
            ShutdownAmf();
            return false;
        }
        if (amf_factory->CreateContext(&amf_context) != AMF_OK || amf_context == nullptr) {
            ShutdownAmf();
            return false;
        }
        if (amf_context->InitDX11(device.Get(), AMF_DX11_1) != AMF_OK) {
            if (amf_context->InitDX11(device.Get(), AMF_DX11_0) != AMF_OK) {
                ShutdownAmf();
                return false;
            }
        }

        const wchar_t* comp_id = L"AMFVideoEncoder_HEVC";
        if (cfg.codec == ZB_WIN_CODEC_H264) {
            comp_id = L"AMFVideoEncoderVCE_AVC";
        } else if (cfg.codec == ZB_WIN_CODEC_AV1) {
            comp_id = L"AMFVideoEncoderHW_AV1";
        }
        if (amf_factory->CreateComponent(amf_context, comp_id, &amf_encoder) != AMF_OK ||
            amf_encoder == nullptr) {
            ShutdownAmf();
            return false;
        }

        const uint32_t fps = std::max(1u, cfg.fps);
        const int64_t avg_bps = static_cast<int64_t>(std::max(500u, cfg.bitrate_kbps)) * 1000LL;
        const int64_t peak_bps =
            static_cast<int64_t>(std::max(cfg.bitrate_kbps, cfg.max_bitrate_kbps)) * 1000LL;
        const int64_t vbv_bits = std::max<int64_t>(avg_bps / static_cast<int64_t>(fps), 16384LL);
        const int64_t slices = static_cast<int64_t>(cfg.slice_count ? cfg.slice_count : 4u);
        const uint32_t ir_frames = std::max<uint32_t>(1u, cfg.intra_refresh_frames ? cfg.intra_refresh_frames : 10u);
        const bool is_10bit = (cfg.enable_10bit != 0 || cfg.pixel_format == zb::win::av::kPixFmtP010);

        if (cfg.codec == ZB_WIN_CODEC_H264) {
            // AMD AMF H.264 Ultra-Low-Latency (Usage=1, 0 B-frames, 4 slices, GDR Intra-Refresh, CBR)
            (void)amf_encoder->SetProperty(L"Usage", AmfVarInt64(1));  // ULTRA_LOW_LATENCY
            (void)amf_encoder->SetProperty(L"QualityPreset", AmfVarInt64(1));  // SPEED
            (void)amf_encoder->SetProperty(L"RateControlMethod", AmfVarInt64(1));  // CBR
            (void)amf_encoder->SetProperty(L"FillerDataEnable", AmfVarBool(false));
            (void)amf_encoder->SetProperty(L"BPicturesPattern", AmfVarInt64(0));
            (void)amf_encoder->SetProperty(L"MaxNumRefFrames", AmfVarInt64(cfg.enable_ltr ? 2 : 1));
            (void)amf_encoder->SetProperty(L"MaxLTRFrames", AmfVarInt64(cfg.enable_ltr ? 2 : 0));
            (void)amf_encoder->SetProperty(L"SlicesPerFrame", AmfVarInt64(slices));
            const int64_t total_mbs = static_cast<int64_t>(((cfg.width + 15) / 16) * ((cfg.height + 15) / 16));
            (void)amf_encoder->SetProperty(
                L"IntraRefreshMBsNumberPerSlot",
                AmfVarInt64(std::max<int64_t>(1, total_mbs / static_cast<int64_t>(ir_frames))));
            (void)amf_encoder->SetProperty(L"LowLatencyInternal", AmfVarBool(true));
            (void)amf_encoder->SetProperty(L"IDRPeriod", AmfVarInt64(0));  // Infinite GOP; on-demand IDR only
            (void)amf_encoder->SetProperty(L"TargetBitrate", AmfVarInt64(avg_bps));
            (void)amf_encoder->SetProperty(L"PeakBitrate", AmfVarInt64(peak_bps));
            (void)amf_encoder->SetProperty(L"VBVBufferSize", AmfVarInt64(vbv_bits));
            (void)amf_encoder->SetProperty(L"FrameSize", AmfVarSize(static_cast<int32_t>(cfg.width), static_cast<int32_t>(cfg.height)));
            (void)amf_encoder->SetProperty(L"FrameRate", AmfVarRate(fps, 1));
        } else if (cfg.codec == ZB_WIN_CODEC_AV1) {
            // AMD AMF AV1 Ultra-Low-Latency (dedicated Av1* property namespace, 0 B-frames, CBR)
            (void)amf_encoder->SetProperty(L"Av1Usage", AmfVarInt64(1));  // ULTRA_LOW_LATENCY
            (void)amf_encoder->SetProperty(L"Av1QualityPreset", AmfVarInt64(70));  // SPEED
            (void)amf_encoder->SetProperty(L"Av1RateControlMethod", AmfVarInt64(3));  // CBR
            (void)amf_encoder->SetProperty(L"Av1FillerData", AmfVarBool(false));
            (void)amf_encoder->SetProperty(L"Av1MaxNumRefFrames", AmfVarInt64(cfg.enable_ltr ? 2 : 1));
            (void)amf_encoder->SetProperty(L"Av1ColorBitDepth", AmfVarInt64(is_10bit ? 10 : 8));
            (void)amf_encoder->SetProperty(L"Av1HeaderInsertionMode", AmfVarInt64(1));
            (void)amf_encoder->SetProperty(L"Av1GopsPerIDR", AmfVarInt64(0));  // Infinite GOP; on-demand IDR only
            (void)amf_encoder->SetProperty(L"Av1TargetBitrate", AmfVarInt64(avg_bps));
            (void)amf_encoder->SetProperty(L"Av1PeakBitrate", AmfVarInt64(peak_bps));
            (void)amf_encoder->SetProperty(L"Av1VBVBufferSize", AmfVarInt64(vbv_bits));
            (void)amf_encoder->SetProperty(L"Av1FrameSize", AmfVarSize(static_cast<int32_t>(cfg.width), static_cast<int32_t>(cfg.height)));
            (void)amf_encoder->SetProperty(L"Av1FrameRate", AmfVarRate(fps, 1));
        } else {
            // AMD AMF HEVC Ultra-Low-Latency (HevcUsage=1, 0 B-frames, 4 slices, GDR Intra-Refresh, CBR)
            (void)amf_encoder->SetProperty(L"HevcUsage", AmfVarInt64(1));  // ULTRA_LOW_LATENCY
            (void)amf_encoder->SetProperty(L"HevcQualityPreset", AmfVarInt64(10));  // SPEED
            (void)amf_encoder->SetProperty(L"HevcRateControlMethod", AmfVarInt64(1));  // CBR
            (void)amf_encoder->SetProperty(L"HevcFillerDataEnable", AmfVarBool(false));
            (void)amf_encoder->SetProperty(L"HevcMaxNumRefFrames", AmfVarInt64(cfg.enable_ltr ? 2 : 1));
            (void)amf_encoder->SetProperty(L"HevcSlicesPerFrame", AmfVarInt64(slices));
            const int64_t total_ctbs = static_cast<int64_t>(((cfg.width + 63) / 64) * ((cfg.height + 63) / 64));
            (void)amf_encoder->SetProperty(
                L"HevcIntraRefreshNumCTBsPerSlot",
                AmfVarInt64(std::max<int64_t>(1, total_ctbs / static_cast<int64_t>(ir_frames))));
            (void)amf_encoder->SetProperty(L"HevcLowLatencyMode", AmfVarBool(true));
            (void)amf_encoder->SetProperty(L"HevcGopsPerIDR", AmfVarInt64(0));
            (void)amf_encoder->SetProperty(L"HevcColorBitDepth", AmfVarInt64(is_10bit ? 10 : 8));
            (void)amf_encoder->SetProperty(L"HevcTargetBitrate", AmfVarInt64(avg_bps));
            (void)amf_encoder->SetProperty(L"HevcPeakBitrate", AmfVarInt64(peak_bps));
            (void)amf_encoder->SetProperty(L"HevcVBVBufferSize", AmfVarInt64(vbv_bits));
            (void)amf_encoder->SetProperty(L"HevcFrameSize", AmfVarSize(static_cast<int32_t>(cfg.width), static_cast<int32_t>(cfg.height)));
            (void)amf_encoder->SetProperty(L"HevcFrameRate", AmfVarRate(fps, 1));
        }

        const AMF_SURFACE_FORMAT amf_fmt = is_10bit ? AMF_SURFACE_P010 : AMF_SURFACE_NV12;
        if (amf_encoder->Init(amf_fmt, static_cast<int32_t>(cfg.width), static_cast<int32_t>(cfg.height)) != AMF_OK) {
            ShutdownAmf();
            return false;
        }
        (void)InitGpuColorConvert(cfg.width, cfg.height, is_10bit);
        backend = ZB_WIN_BACKEND_AMF;
        return true;
    }

    void PopulateVplParams(const ZbWinEncoderConfig& cfg) noexcept {
        std::memset(&vpl_param, 0, sizeof(vpl_param));
        std::memset(&vpl_ext_co2, 0, sizeof(vpl_ext_co2));
        std::memset(&vpl_ext_co3, 0, sizeof(vpl_ext_co3));

        const uint32_t fps = std::max(1u, cfg.fps);
        const bool is_10bit = (cfg.enable_10bit != 0 || cfg.pixel_format == zb::win::av::kPixFmtP010);
        const uint16_t slices = static_cast<uint16_t>(cfg.slice_count ? cfg.slice_count : 4u);
        const uint16_t ir_cnt = static_cast<uint16_t>(cfg.intra_refresh_frames ? cfg.intra_refresh_frames : 10u);

        vpl_param.AsyncDepth = 1;  // Strictly depth 1: zero frame queueing
        vpl_param.IOPattern = MFX_IOPATTERN_IN_VIDEO_MEMORY;
        vpl_param.mfx.LowPower = MFX_CODINGOPTION_ON;  // Intel Xe/Arc fixed-function VDEnc
        vpl_param.mfx.CodecId = (cfg.codec == ZB_WIN_CODEC_H264)
                                    ? MFX_CODEC_AVC
                                    : ((cfg.codec == ZB_WIN_CODEC_AV1) ? MFX_CODEC_AV1 : MFX_CODEC_HEVC);
        vpl_param.mfx.TargetUsage = MFX_TARGETUSAGE_BEST_SPEED;
        vpl_param.mfx.GopPicSize = 0xFFFFu;  // Infinite GOP, no periodic IDR bursts
        vpl_param.mfx.GopRefDist = 1;        // Strictly 0 B-frames (IPPP...)
        vpl_param.mfx.RateControlMethod = MFX_RATECONTROL_CBR;
        const uint32_t max_req_kbps = std::max(cfg.bitrate_kbps, cfg.max_bitrate_kbps);
        // Scale via BRCParamMultiplier when target/max exceeds u16 (65 Mbps) so 4K@144 (85-120 Mbps)
        // never gets truncated at 65 Mbps on Intel Arc/Xe VDEnc.
        const uint16_t brc_mult =
            (max_req_kbps > 65000u) ? static_cast<uint16_t>((max_req_kbps + 64999u) / 65000u) : 1u;
        vpl_param.mfx.BRCParamMultiplier = brc_mult;
        vpl_param.mfx.TargetKbps = static_cast<uint16_t>(
            std::min<uint32_t>(std::max<uint32_t>(1u, cfg.bitrate_kbps / brc_mult), 65000u));
        vpl_param.mfx.MaxKbps = static_cast<uint16_t>(
            std::min<uint32_t>(std::max<uint32_t>(1u, max_req_kbps / brc_mult), 65000u));
        const uint32_t raw_buf_kb = std::max<uint32_t>(8u, (cfg.bitrate_kbps / 8u) / fps);
        vpl_param.mfx.BufferSizeInKB = static_cast<uint16_t>(
            std::min<uint32_t>(std::max<uint32_t>(1u, raw_buf_kb / brc_mult), 65000u));
        vpl_param.mfx.InitialDelayInKB = vpl_param.mfx.BufferSizeInKB;
        vpl_param.mfx.NumSlice = slices;
        vpl_param.mfx.NumRefFrame = cfg.enable_ltr ? 2u : 1u;

        vpl_param.mfx.FrameInfo.FourCC = is_10bit ? MFX_FOURCC_P010 : MFX_FOURCC_NV12;
        vpl_param.mfx.FrameInfo.ChromaFormat = MFX_CHROMAFORMAT_YUV420;
        vpl_param.mfx.FrameInfo.PicStruct = MFX_PICSTRUCT_PROGRESSIVE;
        vpl_param.mfx.FrameInfo.BitDepthLuma = is_10bit ? 10 : 8;
        vpl_param.mfx.FrameInfo.BitDepthChroma = is_10bit ? 10 : 8;
        vpl_param.mfx.FrameInfo.Shift = is_10bit ? 1 : 0;
        vpl_param.mfx.FrameInfo.Width = static_cast<uint16_t>((cfg.width + 15u) & ~15u);
        vpl_param.mfx.FrameInfo.Height = static_cast<uint16_t>((cfg.height + 15u) & ~15u);
        vpl_param.mfx.FrameInfo.CropW = static_cast<uint16_t>(cfg.width);
        vpl_param.mfx.FrameInfo.CropH = static_cast<uint16_t>(cfg.height);
        vpl_param.mfx.FrameInfo.FrameRateExtN = fps;
        vpl_param.mfx.FrameInfo.FrameRateExtD = 1;

        vpl_ext_co2.Header.BufferId = MFX_EXTBUFF_CODING_OPTION2;
        vpl_ext_co2.Header.BufferSz = sizeof(vpl_ext_co2);
        vpl_ext_co2.IntRefType = MFX_REFRESH_HORIZONTAL;
        vpl_ext_co2.IntRefCycleSize = ir_cnt;
        vpl_ext_co2.RepeatPPS = MFX_CODINGOPTION_ON;
        vpl_ext_co2.LookAheadDepth = 0;

        vpl_ext_co3.Header.BufferId = MFX_EXTBUFF_CODING_OPTION3;
        vpl_ext_co3.Header.BufferSz = sizeof(vpl_ext_co3);
        vpl_ext_co3.LowDelayBRC = MFX_CODINGOPTION_ON;
        vpl_ext_co3.ExtBrcAdaptiveLTR = cfg.enable_ltr ? MFX_CODINGOPTION_ON : MFX_CODINGOPTION_OFF;

        vpl_ext_ptrs[0] = &vpl_ext_co2.Header;
        vpl_ext_ptrs[1] = &vpl_ext_co3.Header;
        vpl_param.ExtParam = vpl_ext_ptrs;
        vpl_param.NumExtParam = 2;
    }

    bool TryInitIntelVpl(const ZbWinEncoderConfig& cfg) noexcept {
        // Delayed dynamic load of Intel oneVPL runtime (zero static dependency).
        vpl_dll = LoadLibraryW(L"libvpl.dll");
        if (vpl_dll == nullptr) {
            vpl_dll = LoadLibraryW(L"libmfx64-gen.dll");
        }
        if (vpl_dll == nullptr) {
            vpl_dll = LoadLibraryW(L"libmfxhw64.dll");
        }
        if (vpl_dll == nullptr) {
            return false;
        }

        vpl_load = reinterpret_cast<PfnMfxLoad>(GetProcAddress(vpl_dll, "MFXLoad"));
        vpl_unload = reinterpret_cast<PfnMfxUnload>(GetProcAddress(vpl_dll, "MFXUnload"));
        vpl_create_cfg = reinterpret_cast<PfnMfxCreateConfig>(GetProcAddress(vpl_dll, "MFXCreateConfig"));
        vpl_set_cfg_prop = reinterpret_cast<PfnMfxSetConfigFilterProperty>(
            GetProcAddress(vpl_dll, "MFXSetConfigFilterProperty"));
        vpl_create_session = reinterpret_cast<PfnMfxCreateSession>(GetProcAddress(vpl_dll, "MFXCreateSession"));
        vpl_close = reinterpret_cast<PfnMfxClose>(GetProcAddress(vpl_dll, "MFXClose"));
        vpl_set_handle = reinterpret_cast<PfnMfxVideoCoreSetHandle>(GetProcAddress(vpl_dll, "MFXVideoCORE_SetHandle"));
        vpl_set_allocator = reinterpret_cast<PfnMfxVideoCoreSetFrameAllocator>(
            GetProcAddress(vpl_dll, "MFXVideoCORE_SetFrameAllocator"));
        vpl_sync_op = reinterpret_cast<PfnMfxVideoCoreSyncOperation>(
            GetProcAddress(vpl_dll, "MFXVideoCORE_SyncOperation"));
        vpl_enc_init = reinterpret_cast<PfnMfxVideoEncodeInit>(GetProcAddress(vpl_dll, "MFXVideoENCODE_Init"));
        vpl_enc_reset = reinterpret_cast<PfnMfxVideoEncodeReset>(GetProcAddress(vpl_dll, "MFXVideoENCODE_Reset"));
        vpl_enc_close = reinterpret_cast<PfnMfxVideoEncodeClose>(GetProcAddress(vpl_dll, "MFXVideoENCODE_Close"));
        vpl_enc_async = reinterpret_cast<PfnMfxVideoEncodeFrameAsync>(
            GetProcAddress(vpl_dll, "MFXVideoENCODE_EncodeFrameAsync"));

        if (!vpl_load || !vpl_unload || !vpl_create_cfg || !vpl_set_cfg_prop || !vpl_create_session ||
            !vpl_close || !vpl_set_handle || !vpl_set_allocator || !vpl_sync_op || !vpl_enc_init ||
            !vpl_enc_close || !vpl_enc_async) {
            ShutdownIntelVpl();
            return false;
        }

        if (FAILED(CreateD3D11DeviceForVendor(0x8086u, true))) {
            ShutdownIntelVpl();
            return false;
        }

        vpl_loader = vpl_load();
        if (vpl_loader == nullptr) {
            ShutdownIntelVpl();
            return false;
        }

        mfxConfig filter_cfg = vpl_create_cfg(vpl_loader);
        if (filter_cfg != nullptr) {
            mfxVariant impl_val{};
            impl_val.Type = MFX_VARIANT_TYPE_U32;
            impl_val.Data.U32 = 2;  // MFX_IMPL_TYPE_HARDWARE
            (void)vpl_set_cfg_prop(
                filter_cfg,
                reinterpret_cast<const uint8_t*>("mfxImplDescription.Impl"),
                impl_val);

            mfxVariant accel_val{};
            accel_val.Type = MFX_VARIANT_TYPE_U32;
            accel_val.Data.U32 = MFX_ACCEL_MODE_VIA_D3D11;  // 0x0300
            (void)vpl_set_cfg_prop(
                filter_cfg,
                reinterpret_cast<const uint8_t*>("mfxImplDescription.AccelerationMode"),
                accel_val);
        }

        if (vpl_create_session(vpl_loader, 0, &vpl_session) != MFX_ERR_NONE || vpl_session == nullptr) {
            ShutdownIntelVpl();
            return false;
        }
        if (vpl_set_handle(vpl_session, MFX_HANDLE_D3D11_DEVICE, device.Get()) != MFX_ERR_NONE) {
            ShutdownIntelVpl();
            return false;
        }

        std::memset(&vpl_allocator, 0, sizeof(vpl_allocator));
        vpl_allocator.pthis = this;
        vpl_allocator.Alloc = &VplAllocAlloc;
        vpl_allocator.Lock = &VplAllocLock;
        vpl_allocator.Unlock = &VplAllocUnlock;
        vpl_allocator.GetHDL = &VplAllocGetHdl;
        vpl_allocator.Free = &VplAllocFree;
        if (vpl_set_allocator(vpl_session, &vpl_allocator) != MFX_ERR_NONE) {
            ShutdownIntelVpl();
            return false;
        }

        PopulateVplParams(cfg);
        mfxStatus st = vpl_enc_init(vpl_session, &vpl_param);
        if (st < MFX_ERR_NONE) {
            // Retry without LowPower VDEnc if legacy Gen9/Gen11 driver rejects fixed-function mode
            vpl_param.mfx.LowPower = MFX_CODINGOPTION_OFF;
            st = vpl_enc_init(vpl_session, &vpl_param);
            if (st < MFX_ERR_NONE) {
                ShutdownIntelVpl();
                return false;
            }
        }

        vpl_bitstream_cap = (cfg.width >= 3840u || cfg.height >= 2160u) ? (4u * 1024u * 1024u) : (2u * 1024u * 1024u);
        vpl_bitstream_mem = new (std::nothrow) uint8_t[vpl_bitstream_cap];
        if (vpl_bitstream_mem == nullptr) {
            ShutdownIntelVpl();
            return false;
        }

        const bool is_10bit = (cfg.enable_10bit != 0 || cfg.pixel_format == zb::win::av::kPixFmtP010);
        (void)InitGpuColorConvert(cfg.width, cfg.height, is_10bit);
        backend = ZB_WIN_BACKEND_INTEL_VPL;
        return true;
    }

    bool TryInitHardwareLadder(const ZbWinEncoderConfig& cfg) noexcept {
        // Strict hardware-first Windows priority chain: NVENC -> AMF -> Intel oneVPL -> HW MFT.
        if (TryInitNvEnc(cfg)) {
            return true;
        }
        ShutdownAll();
        if (TryInitAmf(cfg)) {
            return true;
        }
        ShutdownAll();
        if (TryInitIntelVpl(cfg)) {
            return true;
        }
        ShutdownAll();
        if (TryInitMftFallback(cfg)) {
            return true;
        }
        ShutdownAll();
        return false;
    }

    bool TryInitMftFallback(const ZbWinEncoderConfig& cfg) noexcept {
        if (!device) {
            if (FAILED(CreateD3D11DeviceForVendor(0))) {
                ShutdownAll();
                return false;
            }
        }

        mfplat_dll = LoadLibraryW(L"mfplat.dll");
        if (mfplat_dll == nullptr) {
            ShutdownAll();
            return false;
        }
        mf_startup = reinterpret_cast<PfnMfStartup>(GetProcAddress(mfplat_dll, "MFStartup"));
        mf_shutdown = reinterpret_cast<PfnMfShutdown>(GetProcAddress(mfplat_dll, "MFShutdown"));
        mf_enum_ex = reinterpret_cast<PfnMftEnumEx>(GetProcAddress(mfplat_dll, "MFTEnumEx"));
        mf_create_dxgi_mgr = reinterpret_cast<PfnMfCreateDxgiDeviceManager>(
            GetProcAddress(mfplat_dll, "MFCreateDXGIDeviceManager"));
        mf_create_media_type = reinterpret_cast<PfnMfCreateMediaType>(
            GetProcAddress(mfplat_dll, "MFCreateMediaType"));
        mf_create_sample = reinterpret_cast<PfnMfCreateSample>(
            GetProcAddress(mfplat_dll, "MFCreateSample"));
        mf_create_memory_buffer = reinterpret_cast<PfnMfCreateMemoryBuffer>(
            GetProcAddress(mfplat_dll, "MFCreateMemoryBuffer"));
        mf_create_dxgi_buf = reinterpret_cast<PfnMfCreateDxgiSurfaceBuffer>(
            GetProcAddress(mfplat_dll, "MFCreateDXGISurfaceBuffer"));

        if (!mf_startup || !mf_shutdown || !mf_enum_ex || !mf_create_dxgi_mgr ||
            !mf_create_media_type || !mf_create_sample || !mf_create_memory_buffer ||
            !mf_create_dxgi_buf) {
            ShutdownMft();
            return false;
        }

        if (FAILED(mf_startup(kMfVersion, 0))) {
            ShutdownMft();
            return false;
        }
        mf_started = true;

        GUID out_subtype = kMfVideoFormatHevc;
        if (cfg.codec == ZB_WIN_CODEC_H264) {
            out_subtype = kMfVideoFormatH264;
        } else if (cfg.codec == ZB_WIN_CODEC_AV1) {
            out_subtype = kMfVideoFormatAv1;
        }

        MFT_REGISTER_TYPE_INFO out_info{kMfMediaTypeVideo, out_subtype};
        IMFActivate** activates = nullptr;
        UINT32 count = 0;
        HRESULT hr = mf_enum_ex(
            kMfCategoryVideoEncoder,
            kMfEnumFlagHardware | kMfEnumFlagSortAndFilter,
            nullptr,
            &out_info,
            &activates,
            &count);
        if (FAILED(hr) || count == 0 || activates == nullptr) {
            ShutdownMft();
            return false;
        }

        hr = activates[0]->ActivateObject(kIidImfTransform, mf_transform.PutVoid());
        for (UINT32 i = 0; i < count; ++i) {
            activates[i]->Release();
        }
        CoTaskMemFree(activates);
        if (FAILED(hr) || !mf_transform) {
            ShutdownMft();
            return false;
        }

        if (SUCCEEDED(mf_create_dxgi_mgr(&mf_reset_token, mf_dxgi_mgr.Put()))) {
            if (SUCCEEDED(mf_dxgi_mgr->ResetDevice(device.Get(), mf_reset_token))) {
                (void)mf_transform->ProcessMessage(
                    kMftMsgSetD3dManager,
                    reinterpret_cast<ULONG_PTR>(mf_dxgi_mgr.Get()));
            }
        }

        if (SUCCEEDED(mf_transform->QueryInterface(kIidICodecApi, mf_codec_api.PutVoid()))) {
            VARIANT v{};
            std::memset(&v, 0, sizeof(v));
            v.vt = VT_BOOL;
            v.boolVal = VARIANT_TRUE;
            (void)mf_codec_api->SetValue(&kCodecApiAvLowLatencyMode, &v);

            std::memset(&v, 0, sizeof(v));
            v.vt = VT_UI4;
            v.ulVal = 0;  // Zero B-frames
            (void)mf_codec_api->SetValue(&kCodecApiAvEncMpvDefaultBPictureCount, &v);

            v.ulVal = 2;  // eAVEncCommonRateControlMode_CBR
            (void)mf_codec_api->SetValue(&kCodecApiAvEncCommonRateControlMode, &v);

            v.ulVal = std::max(500u, cfg.bitrate_kbps) * 1000u;
            (void)mf_codec_api->SetValue(&kCodecApiAvEncCommonMeanBitRate, &v);

            v.ulVal = std::max(cfg.bitrate_kbps, cfg.max_bitrate_kbps) * 1000u;
            (void)mf_codec_api->SetValue(&kCodecApiAvEncCommonMaxBitRate, &v);

            // Prevent MFT default 30-60 frame periodic IDR bursts (0.25-0.5s periodic stutter at 120Hz).
            const uint32_t fps_clamped = std::max(15u, cfg.fps);
            v.ulVal = fps_clamped * 300u;
            (void)mf_codec_api->SetValue(&kCodecApiAvEncMpvGopSize, &v);

            // Tight ~2-frame HRD/CPB buffer in bytes to eliminate micro-burst queue spikes.
            const uint32_t cpb_bytes = std::max<uint32_t>(
                (std::max(500u, cfg.bitrate_kbps) * 1000u) / (fps_clamped * 4u),
                65536u);
            v.ulVal = cpb_bytes;
            (void)mf_codec_api->SetValue(&kCodecApiAvEncCommonBufferSize, &v);

            // Best-effort Gradual Intra-Refresh so keyframe recovery avoids giant IDR spikes.
            v.ulVal = std::max<uint32_t>(1u, cfg.intra_refresh_frames ? cfg.intra_refresh_frames : 10u);
            (void)mf_codec_api->SetValue(&kCodecApiAvEncVideoGradualIntraRefresh, &v);
        }

        const UINT64 frame_size = (static_cast<UINT64>(cfg.width) << 32) | cfg.height;
        const UINT64 frame_rate = (static_cast<UINT64>(std::max(1u, cfg.fps)) << 32) | 1u;

        ZbComPtr<IMFMediaType> out_type;
        if (FAILED(mf_create_media_type(out_type.Put()))) {
            ShutdownMft();
            return false;
        }
        (void)out_type->SetGUID(kMfMtMajorType, kMfMediaTypeVideo);
        (void)out_type->SetGUID(kMfMtSubtype, out_subtype);
        (void)out_type->SetUINT32(kMfMtAvgBitrate, std::max(500u, cfg.bitrate_kbps) * 1000u);
        (void)out_type->SetUINT64(kMfMtFrameSize, frame_size);
        (void)out_type->SetUINT64(kMfMtFrameRate, frame_rate);
        (void)out_type->SetUINT32(kMfMtInterlaceMode, 2);  // MFVideoInterlace_Progressive
        if (FAILED(mf_transform->SetOutputType(0, out_type.Get(), 0))) {
            ShutdownMft();
            return false;
        }

        ZbComPtr<IMFMediaType> in_type;
        if (FAILED(mf_create_media_type(in_type.Put()))) {
            ShutdownMft();
            return false;
        }
        (void)in_type->SetGUID(kMfMtMajorType, kMfMediaTypeVideo);
        (void)in_type->SetGUID(kMfMtSubtype, kMfVideoFormatNv12);
        (void)in_type->SetUINT64(kMfMtFrameSize, frame_size);
        (void)in_type->SetUINT64(kMfMtFrameRate, frame_rate);
        (void)in_type->SetUINT32(kMfMtInterlaceMode, 2);
        if (FAILED(mf_transform->SetInputType(0, in_type.Get(), 0))) {
            ShutdownMft();
            return false;
        }

        // Pre-allocate GPU NV12 texture + D3D11 VideoProcessor for zero-CPU color conversion when input is BGRA.
        D3D11_TEXTURE2D_DESC nv12_desc{};
        nv12_desc.Width = cfg.width;
        nv12_desc.Height = cfg.height;
        nv12_desc.MipLevels = 1;
        nv12_desc.ArraySize = 1;
        nv12_desc.Format = DXGI_FORMAT_NV12;
        nv12_desc.SampleDesc.Count = 1;
        nv12_desc.Usage = D3D11_USAGE_DEFAULT;
        nv12_desc.BindFlags = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        if (FAILED(device->CreateTexture2D(&nv12_desc, nullptr, mf_nv12_tex.Put()))) {
            ShutdownMft();
            return false;
        }

        if (SUCCEEDED(device->QueryInterface(IID_PPV_ARGS(mf_video_dev.Put()))) &&
            SUCCEEDED(context->QueryInterface(IID_PPV_ARGS(mf_video_ctx.Put())))) {
            D3D11_VIDEO_PROCESSOR_CONTENT_DESC vp_desc{};
            vp_desc.InputFrameFormat = D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE;
            vp_desc.InputWidth = cfg.width;
            vp_desc.InputHeight = cfg.height;
            vp_desc.OutputWidth = cfg.width;
            vp_desc.OutputHeight = cfg.height;
            vp_desc.Usage = D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;
            if (SUCCEEDED(mf_video_dev->CreateVideoProcessorEnumerator(&vp_desc, mf_vp_enum.Put()))) {
                (void)mf_video_dev->CreateVideoProcessor(mf_vp_enum.Get(), 0, mf_vp.Put());
            }
        }

        (void)mf_transform->ProcessMessage(kMftMsgNotifyBeginStreaming, 0);
        (void)mf_transform->ProcessMessage(kMftMsgNotifyStartOfStream, 0);
        backend = ZB_WIN_BACKEND_MEDIA_FOUNDATION;
        return true;
    }

    bool IsSameD3D11Device(const ZbWinCapturedFrame* frame) const noexcept {
        if (frame->d3d11_texture == nullptr || !device) {
            return false;
        }
        auto* raw = static_cast<ID3D11Texture2D*>(frame->d3d11_texture);
        ZbComPtr<ID3D11Device> tex_dev;
        raw->GetDevice(tex_dev.Put());
        return tex_dev.Get() == device.Get();
    }

    ZbWinStatus AcquireEncoderTexture(
        const ZbWinCapturedFrame* frame,
        ZbComPtr<ID3D11Texture2D>& out_tex,
        ZbComPtr<IDXGIKeyedMutex>& out_mutex,
        bool& out_acquired_mutex
    ) noexcept {
        out_acquired_mutex = false;
        if (IsSameD3D11Device(frame)) {
            auto* raw = static_cast<ID3D11Texture2D*>(frame->d3d11_texture);
            raw->AddRef();
            out_tex.Reset(raw);
            return ZB_WIN_OK;
        }
        if (frame->shared_nt_handle != nullptr) {
            ZbComPtr<ID3D11Device1> dev1;
            if (SUCCEEDED(device->QueryInterface(IID_PPV_ARGS(dev1.Put())))) {
                HRESULT hr = dev1->OpenSharedResource1(frame->shared_nt_handle, IID_PPV_ARGS(out_tex.Put()));
                if (SUCCEEDED(hr) && out_tex) {
                    if (SUCCEEDED(out_tex->QueryInterface(IID_PPV_ARGS(out_mutex.Put()))) &&
                        out_mutex && frame->keyed_mutex_key != 0) {
                        if (out_mutex->AcquireSync(frame->keyed_mutex_key, 16) != S_OK) {
                            out_mutex.Reset();
                            out_tex.Reset();
                            return ZB_WIN_ERR_TIMEOUT;
                        }
                        out_acquired_mutex = true;
                    }
                    return ZB_WIN_OK;
                }
                return ZbHresultToStatus(hr);
            }
        }
        return ZB_WIN_ERR_INVALID_ARG;
    }

    ZbWinStatus EncodeWithNvEnc(
        const ZbWinCapturedFrame* frame,
        bool force_idr,
        int16_t mark_ltr_slot,
        ZbWinEncodedSliceCallback cb,
        void* user_ctx
    ) noexcept {
        if (nv_encoder == nullptr || nv_bitstream == nullptr || !device) {
            return ZB_WIN_ERR_ENCODER_UNAVAILABLE;
        }
        const bool same_dev = IsSameD3D11Device(frame);
        void* lookup_key = same_dev ? frame->d3d11_texture : frame->shared_nt_handle;
        if (lookup_key == nullptr) {
            return ZB_WIN_ERR_INVALID_ARG;
        }

        const NV_ENC_BUFFER_FORMAT buf_fmt = MapZbFormatToNvEnc(frame->pixel_format);
        NvEncRegisteredEntry* entry = nullptr;
        for (auto& slot : reg_cache) {
            if (slot.registered != nullptr &&
                slot.key_id == lookup_key &&
                slot.format == buf_fmt &&
                slot.width == frame->width &&
                slot.height == frame->height) {
                entry = &slot;
                break;
            }
        }

        bool acquired_km = false;
        if (entry != nullptr) {
            if (!same_dev && entry->owned_keyed_mutex && frame->keyed_mutex_key != 0) {
                if (entry->owned_keyed_mutex->AcquireSync(frame->keyed_mutex_key, 16) != S_OK) {
                    return ZB_WIN_ERR_TIMEOUT;
                }
                acquired_km = true;
            }
        } else {
            ZbComPtr<ID3D11Texture2D> shared_tex;
            ZbComPtr<IDXGIKeyedMutex> shared_km;
            ID3D11Texture2D* tex_to_register = nullptr;
            if (same_dev) {
                tex_to_register = static_cast<ID3D11Texture2D*>(frame->d3d11_texture);
            } else {
                ZbComPtr<ID3D11Device1> dev1;
                if (FAILED(device->QueryInterface(IID_PPV_ARGS(dev1.Put())))) {
                    return ZB_WIN_ERR_INTERNAL;
                }
                HRESULT ohr = dev1->OpenSharedResource1(
                    frame->shared_nt_handle, IID_PPV_ARGS(shared_tex.Put()));
                if (FAILED(ohr) || !shared_tex) {
                    return ZbHresultToStatus(ohr);
                }
                if (SUCCEEDED(shared_tex->QueryInterface(IID_PPV_ARGS(shared_km.Put()))) &&
                    shared_km && frame->keyed_mutex_key != 0) {
                    if (shared_km->AcquireSync(frame->keyed_mutex_key, 16) != S_OK) {
                        return ZB_WIN_ERR_TIMEOUT;
                    }
                    acquired_km = true;
                }
                tex_to_register = shared_tex.Get();
            }

            entry = &reg_cache[reg_evict_idx % kRegCacheSize];
            reg_evict_idx = (reg_evict_idx + 1) % kRegCacheSize;
            if (entry->registered != nullptr) {
                (void)nv_fn.nvEncUnregisterResource(nv_encoder, entry->registered);
                entry->registered = nullptr;
            }
            entry->key_id = nullptr;
            entry->owned_keyed_mutex.Reset();
            entry->owned_shared_tex.Reset();

            D3D11_TEXTURE2D_DESC tdesc{};
            tex_to_register->GetDesc(&tdesc);

            NV_ENC_REGISTER_RESOURCE reg{};
            reg.version = NvEncStructVersion(4);
            reg.resourceType = NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
            reg.width = tdesc.Width;
            reg.height = tdesc.Height;
            reg.subResourceIndex = frame->subresource_index;
            reg.resourceToRegister = tex_to_register;
            reg.bufferFormat = buf_fmt;
            reg.bufferUsage = NV_ENC_INPUT_IMAGE;
            if (nv_fn.nvEncRegisterResource(nv_encoder, &reg) != NV_ENC_SUCCESS) {
                if (acquired_km && shared_km) {
                    (void)shared_km->ReleaseSync(0);
                }
                return ZB_WIN_ERR_INTERNAL;
            }
            entry->key_id = lookup_key;
            entry->registered = reg.registeredResource;
            entry->format = buf_fmt;
            entry->width = tdesc.Width;
            entry->height = tdesc.Height;
            if (!same_dev) {
                entry->owned_shared_tex = std::move(shared_tex);
                entry->owned_keyed_mutex = std::move(shared_km);
            }
        }

        NV_ENC_MAP_INPUT_RESOURCE map_res{};
        map_res.version = NvEncStructVersion(4);
        map_res.subResourceIndex = frame->subresource_index;
        map_res.registeredResource = entry->registered;
        if (nv_fn.nvEncMapInputResource(nv_encoder, &map_res) != NV_ENC_SUCCESS) {
            if (acquired_km && entry->owned_keyed_mutex) {
                (void)entry->owned_keyed_mutex->ReleaseSync(0);
            }
            return ZB_WIN_ERR_INTERNAL;
        }

        NV_ENC_PIC_PARAMS pic{};
        pic.version = NvEncStructVersion(6);
        pic.inputWidth = frame->width;
        pic.inputHeight = frame->height;
        pic.inputBuffer = map_res.mappedResource;
        pic.outputBitstream = nv_bitstream;
        pic.bufferFmt = map_res.mappedBufferFmt;
        pic.pictureStruct = NV_ENC_PIC_STRUCT_FRAME;
        pic.frameIdx = static_cast<uint32_t>(encode_seq);
        pic.inputTimeStamp = frame->capture_done_us;
        pic.completionEvent = nv_async_enabled ? nv_async_event : nullptr;

        if (force_idr) {
            pic.encodePicFlags |= NV_ENC_PIC_FLAG_FORCEIDR | NV_ENC_PIC_FLAG_OUTPUT_SPSPPS;
        }
        if (mark_ltr_slot >= 0 && config.enable_ltr) {
            if (config.codec == ZB_WIN_CODEC_H264) {
                pic.codecPicParams.h264PicParams.ltrMarkFrame = 1;
                pic.codecPicParams.h264PicParams.ltrMarkFrameIdx = static_cast<uint32_t>(mark_ltr_slot);
            } else if (config.codec == ZB_WIN_CODEC_HEVC) {
                pic.codecPicParams.hevcPicParams.ltrMarkFrame = 1;
                pic.codecPicParams.hevcPicParams.ltrMarkFrameIdx = static_cast<uint32_t>(mark_ltr_slot);
            }
        }

        NVENCSTATUS enc_st = nv_fn.nvEncEncodePicture(nv_encoder, &pic);
        if (enc_st == NV_ENC_SUCCESS && nv_async_enabled && nv_async_event != nullptr) {
            (void)WaitForSingleObject(nv_async_event, 100);
        }

        ZbWinStatus result = ZB_WIN_OK;
        if (enc_st == NV_ENC_SUCCESS) {
            NV_ENC_LOCK_BITSTREAM lock{};
            lock.version = NvEncStructVersion(2);
            lock.outputBitstream = nv_bitstream;
            if (nv_fn.nvEncLockBitstream(nv_encoder, &lock) == NV_ENC_SUCCESS) {
                const uint64_t done_us = ZbQpcNowUs();
                const bool is_idr = (lock.pictureType == NV_ENC_PIC_TYPE_IDR);
                const bool is_gdr = !is_idr && (config.intra_refresh_frames > 0);
                EmitAnnexBSlices(
                    config.codec,
                    static_cast<const uint8_t*>(lock.bitstreamBufferPtr),
                    lock.bitstreamSizeInBytes,
                    frame->frame_seq,
                    is_idr,
                    is_gdr,
                    done_us,
                    cb,
                    user_ctx);
                (void)nv_fn.nvEncUnlockBitstream(nv_encoder, nv_bitstream);
            } else {
                result = ZB_WIN_ERR_INTERNAL;
            }
        } else if (enc_st == NV_ENC_ERR_DEVICE_REMOVED) {
            result = ZB_WIN_ERR_DEVICE_LOST;
        } else if (enc_st != NV_ENC_ERR_NEED_MORE_INPUT) {
            result = ZB_WIN_ERR_INTERNAL;
        }

        (void)nv_fn.nvEncUnmapInputResource(nv_encoder, map_res.mappedResource);
        if (acquired_km && entry->owned_keyed_mutex) {
            (void)entry->owned_keyed_mutex->ReleaseSync(0);
        }
        ++encode_seq;
        return result;
    }

    ZbWinStatus EncodeWithAmf(
        const ZbWinCapturedFrame* frame,
        bool force_idr,
        int16_t mark_ltr_slot,
        ZbWinEncodedSliceCallback cb,
        void* user_ctx
    ) noexcept {
        if (amf_encoder == nullptr || amf_context == nullptr || !device) {
            return ZB_WIN_ERR_ENCODER_UNAVAILABLE;
        }
        if (IsDeviceRemovedOrReset()) {
            return ZB_WIN_ERR_DEVICE_LOST;
        }
        ZbComPtr<ID3D11Texture2D> input_tex;
        ZbComPtr<IDXGIKeyedMutex> km;
        bool acquired_km = false;
        ZbWinStatus st = AcquireEncoderTexture(frame, input_tex, km, acquired_km);
        if (st != ZB_WIN_OK) {
            return IsDeviceRemovedOrReset() ? ZB_WIN_ERR_DEVICE_LOST : st;
        }

        ID3D11Texture2D* enc_tex = EnsureGpuYuvSurface(input_tex.Get(), frame->subresource_index, frame->pixel_format);
        AMFSurface* amf_surface = nullptr;
        AMF_RESULT res = amf_context->CreateSurfaceFromDX11Native(enc_tex, &amf_surface, nullptr);
        if (res != AMF_OK || amf_surface == nullptr) {
            if (acquired_km && km) {
                (void)km->ReleaseSync(0);
            }
            return IsDeviceRemovedOrReset() ? ZB_WIN_ERR_DEVICE_LOST : ZB_WIN_ERR_INTERNAL;
        }

        amf_surface->SetPts(static_cast<int64_t>(frame->capture_done_us));
        if (force_idr) {
            if (config.codec == ZB_WIN_CODEC_H264) {
                (void)amf_surface->SetProperty(L"ForcePictureType", AmfVarInt64(1));  // IDR
            } else if (config.codec == ZB_WIN_CODEC_AV1) {
                (void)amf_surface->SetProperty(L"Av1ForceFrameType", AmfVarInt64(1));  // KEY
                (void)amf_surface->SetProperty(L"Av1ForceInsertSequenceHeader", AmfVarBool(true));
            } else {
                (void)amf_surface->SetProperty(L"HevcForcePictureType", AmfVarInt64(1));  // IDR
                (void)amf_surface->SetProperty(L"HevcInsertHeader", AmfVarBool(true));
            }
        }
        if (mark_ltr_slot >= 0 && config.enable_ltr) {
            if (config.codec == ZB_WIN_CODEC_H264) {
                (void)amf_surface->SetProperty(L"MarkCurrentWithLTRIndex", AmfVarInt64(mark_ltr_slot));
            } else if (config.codec == ZB_WIN_CODEC_HEVC) {
                (void)amf_surface->SetProperty(L"HevcMarkCurrentWithLTRIndex", AmfVarInt64(mark_ltr_slot));
            }
        }

        res = amf_encoder->SubmitInput(amf_surface);
        (void)amf_surface->Release();
        if (acquired_km && km) {
            (void)km->ReleaseSync(0);
        }
        if (res != AMF_OK && res != AMF_REPEAT && res != AMF_NEED_MORE_INPUT) {
            return IsDeviceRemovedOrReset() ? ZB_WIN_ERR_DEVICE_LOST : ZB_WIN_ERR_INTERNAL;
        }

        AMFData* out_data = nullptr;
        res = amf_encoder->QueryOutput(&out_data);
        if (res == AMF_OK && out_data != nullptr) {
            AMFBuffer* out_buf = nullptr;
            if (out_data->QueryInterface(kAmfIidBuffer, reinterpret_cast<void**>(&out_buf)) == AMF_OK &&
                out_buf != nullptr) {
                const auto* ptr = static_cast<const uint8_t*>(out_buf->GetNative());
                const size_t len = out_buf->GetSize();
                if (ptr != nullptr && len > 0) {
                    const uint64_t done_us = ZbQpcNowUs();
                    EmitAnnexBSlices(
                        config.codec,
                        ptr,
                        len,
                        frame->frame_seq,
                        force_idr || (encode_seq == 0),
                        !force_idr && (config.intra_refresh_frames > 0),
                        done_us,
                        cb,
                        user_ctx);
                }
                (void)out_buf->Release();
            }
            (void)out_data->Release();
        } else if (res != AMF_REPEAT && res != AMF_NEED_MORE_INPUT) {
            return IsDeviceRemovedOrReset() ? ZB_WIN_ERR_DEVICE_LOST : ZB_WIN_ERR_INTERNAL;
        }

        ++encode_seq;
        return ZB_WIN_OK;
    }

    ZbWinStatus EncodeWithIntelVpl(
        const ZbWinCapturedFrame* frame,
        bool force_idr,
        ZbWinEncodedSliceCallback cb,
        void* user_ctx
    ) noexcept {
        if (vpl_session == nullptr || vpl_enc_async == nullptr || vpl_sync_op == nullptr ||
            vpl_bitstream_mem == nullptr || !device) {
            return ZB_WIN_ERR_ENCODER_UNAVAILABLE;
        }
        if (IsDeviceRemovedOrReset()) {
            return ZB_WIN_ERR_DEVICE_LOST;
        }
        ZbComPtr<ID3D11Texture2D> input_tex;
        ZbComPtr<IDXGIKeyedMutex> km;
        bool acquired_km = false;
        ZbWinStatus st = AcquireEncoderTexture(frame, input_tex, km, acquired_km);
        if (st != ZB_WIN_OK) {
            return IsDeviceRemovedOrReset() ? ZB_WIN_ERR_DEVICE_LOST : st;
        }

        ID3D11Texture2D* enc_tex = EnsureGpuYuvSurface(input_tex.Get(), frame->subresource_index, frame->pixel_format);
        const uintptr_t enc_subres = (enc_tex == input_tex.Get()) ? static_cast<uintptr_t>(frame->subresource_index) : 0u;
        ZbVplD3d11Mid surface_mid{enc_tex, enc_subres, false};

        mfxFrameSurface1 surf{};
        surf.Info = vpl_param.mfx.FrameInfo;
        surf.Data.MemId = static_cast<mfxMemId>(&surface_mid);
        surf.Data.TimeStamp = frame->capture_done_us;

        mfxBitstream bs{};
        bs.Data = vpl_bitstream_mem;
        bs.MaxLength = vpl_bitstream_cap;

        mfxEncodeCtrl ctrl{};
        if (force_idr) {
            ctrl.FrameType = static_cast<uint16_t>(MFX_FRAMETYPE_I | MFX_FRAMETYPE_IDR | MFX_FRAMETYPE_REF);
        }

        mfxSyncPoint syncp = nullptr;
        mfxStatus mfx_st = vpl_enc_async(
            vpl_session,
            force_idr ? &ctrl : nullptr,
            &surf,
            &bs,
            &syncp);
        uint32_t busy_retries = 0;
        while (mfx_st == MFX_WRN_DEVICE_BUSY && busy_retries < kMaxVplBusyRetries) {
            if (IsDeviceRemovedOrReset()) {
                mfx_st = MFX_ERR_DEVICE_LOST;
                break;
            }
            ++busy_retries;
            Sleep(1);
            mfx_st = vpl_enc_async(vpl_session, force_idr ? &ctrl : nullptr, &surf, &bs, &syncp);
        }
        if (mfx_st == MFX_WRN_DEVICE_BUSY) {
            if (acquired_km && km) {
                (void)km->ReleaseSync(0);
            }
            return IsDeviceRemovedOrReset() ? ZB_WIN_ERR_DEVICE_LOST : ZB_WIN_ERR_TIMEOUT;
        }

        if (mfx_st == MFX_ERR_NONE && syncp != nullptr) {
            mfx_st = vpl_sync_op(vpl_session, syncp, 100);
        }
        if (acquired_km && km) {
            (void)km->ReleaseSync(0);
        }

        if (mfx_st == MFX_ERR_DEVICE_LOST || IsDeviceRemovedOrReset()) {
            return ZB_WIN_ERR_DEVICE_LOST;
        }
        if (mfx_st == MFX_ERR_MORE_DATA) {
            ++encode_seq;
            return ZB_WIN_OK;
        }
        if (mfx_st < MFX_ERR_NONE) {
            return ZB_WIN_ERR_INTERNAL;
        }

        if (bs.Data != nullptr && bs.DataLength > 0) {
            const uint64_t done_us = ZbQpcNowUs();
            const bool is_idr = force_idr || ((bs.FrameType & MFX_FRAMETYPE_IDR) != 0);
            EmitAnnexBSlices(
                config.codec,
                bs.Data + bs.DataOffset,
                bs.DataLength,
                frame->frame_seq,
                is_idr,
                !is_idr && (config.intra_refresh_frames > 0),
                done_us,
                cb,
                user_ctx);
        }

        ++encode_seq;
        return ZB_WIN_OK;
    }

    ZbWinStatus EncodeWithMft(
        const ZbWinCapturedFrame* frame,
        bool force_idr,
        ZbWinEncodedSliceCallback cb,
        void* user_ctx
    ) noexcept {
        if (!mf_transform || !mf_create_dxgi_buf || !mf_create_sample || !mf_create_memory_buffer || !device) {
            return ZB_WIN_ERR_ENCODER_UNAVAILABLE;
        }
        ZbComPtr<ID3D11Texture2D> input_tex;
        ZbComPtr<IDXGIKeyedMutex> km;
        bool acquired_km = false;
        ZbWinStatus st = AcquireEncoderTexture(frame, input_tex, km, acquired_km);
        if (st != ZB_WIN_OK) {
            return st;
        }

        ID3D11Texture2D* mft_tex = input_tex.Get();
        if (frame->pixel_format != zb::win::av::kPixFmtNv12 && mf_vp && mf_video_dev && mf_video_ctx && mf_nv12_tex) {
            D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC ivd{};
            ivd.ViewDimension = D3D11_VPIV_DIMENSION_TEXTURE2D;
            ivd.Texture2D.ArraySlice = frame->subresource_index;
            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC ovd{};
            ovd.ViewDimension = D3D11_VPOV_DIMENSION_TEXTURE2D;

            ZbComPtr<ID3D11VideoProcessorInputView> iv;
            ZbComPtr<ID3D11VideoProcessorOutputView> ov;
            if (SUCCEEDED(mf_video_dev->CreateVideoProcessorInputView(input_tex.Get(), mf_vp_enum.Get(), &ivd, iv.Put())) &&
                SUCCEEDED(mf_video_dev->CreateVideoProcessorOutputView(mf_nv12_tex.Get(), mf_vp_enum.Get(), &ovd, ov.Put()))) {
                D3D11_VIDEO_PROCESSOR_STREAM stream{};
                stream.Enable = TRUE;
                stream.pInputSurface = iv.Get();
                if (SUCCEEDED(mf_video_ctx->VideoProcessorBlt(mf_vp.Get(), ov.Get(), 0, 1, &stream))) {
                    mft_tex = mf_nv12_tex.Get();
                }
            }
        }

        if (force_idr && mf_codec_api) {
            VARIANT v{};
            std::memset(&v, 0, sizeof(v));
            v.vt = VT_UI4;
            v.ulVal = 1;
            (void)mf_codec_api->SetValue(&kCodecApiAvEncVideoForceKeyFrame, &v);
        }

        ZbComPtr<IMFMediaBuffer> dxgi_buf;
        HRESULT hr = mf_create_dxgi_buf(
            __uuidof(ID3D11Texture2D),
            mft_tex,
            0,
            FALSE,
            dxgi_buf.Put());
        if (FAILED(hr) || !dxgi_buf) {
            if (acquired_km && km) {
                (void)km->ReleaseSync(0);
            }
            return ZbHresultToStatus(hr);
        }

        ZbComPtr<IMFSample> in_sample;
        hr = mf_create_sample(in_sample.Put());
        if (FAILED(hr) || !in_sample) {
            if (acquired_km && km) {
                (void)km->ReleaseSync(0);
            }
            return ZbHresultToStatus(hr);
        }
        (void)in_sample->AddBuffer(dxgi_buf.Get());
        (void)in_sample->SetSampleTime(static_cast<LONGLONG>(frame->capture_done_us * 10ULL));
        const LONGLONG dur = static_cast<LONGLONG>(10000000ULL / std::max(1u, config.fps));
        (void)in_sample->SetSampleDuration(dur);

        hr = mf_transform->ProcessInput(0, in_sample.Get(), 0);
        if (acquired_km && km) {
            (void)km->ReleaseSync(0);
        }
        if (FAILED(hr)) {
            return ZbHresultToStatus(hr);
        }

        MFT_OUTPUT_STREAM_INFO osi{};
        if (FAILED(mf_transform->GetOutputStreamInfo(0, &osi))) {
            return ZB_WIN_ERR_INTERNAL;
        }
        ZbComPtr<IMFSample> out_sample;
        MFT_OUTPUT_DATA_BUFFER out_buf{};
        out_buf.dwStreamID = 0;
        if ((osi.dwFlags & 0x00000100u) == 0) {
            if (FAILED(mf_create_sample(out_sample.Put()))) {
                return ZB_WIN_ERR_OUT_OF_MEMORY;
            }
            const DWORD alloc_sz = std::max<DWORD>(osi.cbSize, 262144u);
            ZbComPtr<IMFMediaBuffer> out_alloc_buf;
            if (FAILED(mf_create_memory_buffer(alloc_sz, out_alloc_buf.Put()))) {
                return ZB_WIN_ERR_OUT_OF_MEMORY;
            }
            (void)out_sample->AddBuffer(out_alloc_buf.Get());
            out_buf.pSample = out_sample.Get();
        }

        DWORD status = 0;
        hr = mf_transform->ProcessOutput(0, 1, &out_buf, &status);
        if (static_cast<uint32_t>(hr) == kMfETransformNeedMoreInput) {
            ++encode_seq;
            return ZB_WIN_OK;
        }
        if (FAILED(hr)) {
            if (out_buf.pSample && out_buf.pSample != out_sample.Get()) {
                out_buf.pSample->Release();
            }
            return ZbHresultToStatus(hr);
        }

        IMFSample* produced = out_buf.pSample;
        if (produced != nullptr) {
            ZbComPtr<IMFMediaBuffer> out_mb;
            if (SUCCEEDED(produced->ConvertToContiguousBuffer(out_mb.Put()))) {
                BYTE* ptr = nullptr;
                DWORD cur_len = 0;
                if (SUCCEEDED(out_mb->Lock(&ptr, nullptr, &cur_len)) && ptr != nullptr && cur_len > 0) {
                    const uint64_t done_us = ZbQpcNowUs();
                    EmitAnnexBSlices(
                        config.codec,
                        ptr,
                        cur_len,
                        frame->frame_seq,
                        force_idr || (encode_seq == 0),
                        !force_idr && (config.intra_refresh_frames > 0),
                        done_us,
                        cb,
                        user_ctx);
                    (void)out_mb->Unlock();
                }
            }
            if (produced != out_sample.Get()) {
                produced->Release();
            }
        }

        ++encode_seq;
        return ZB_WIN_OK;
    }
};

}  // namespace

extern "C" {

ZbWinStatus zb_win_encoder_create(
    const ZbWinEncoderConfig* config,
    ZbWinBackend* out_backend,
    void** out_handle
) {
    if (config == nullptr || out_backend == nullptr || out_handle == nullptr ||
        config->width == 0 || config->height == 0 || config->fps == 0 ||
        config->zero_reorder_delay == 0) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    *out_handle = nullptr;

    auto* ctx = new (std::nothrow) ZbWinEncoderContext();
    if (ctx == nullptr) {
        return ZB_WIN_ERR_OUT_OF_MEMORY;
    }
    ctx->config = *config;

    if (!ctx->TryInitHardwareLadder(*config)) {
        delete ctx;
        return ZB_WIN_ERR_ENCODER_UNAVAILABLE;
    }

    *out_backend = ctx->backend;
    *out_handle = ctx;
    return ZB_WIN_OK;
}

ZbWinStatus zb_win_encoder_encode(
    void* handle,
    const ZbWinCapturedFrame* frame,
    bool force_idr,
    int16_t mark_ltr_slot,
    ZbWinEncodedSliceCallback cb,
    void* user_ctx
) {
    if (handle == nullptr || frame == nullptr || cb == nullptr ||
        (frame->d3d11_texture == nullptr && frame->shared_nt_handle == nullptr)) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    auto* ctx = static_cast<ZbWinEncoderContext*>(handle);
    if (ctx->backend == ZB_WIN_BACKEND_SOFTWARE || !ctx->device) {
        return ZB_WIN_ERR_ENCODER_UNAVAILABLE;
    }
    if (ctx->IsDeviceRemovedOrReset()) {
        return ZB_WIN_ERR_DEVICE_LOST;
    }

    const bool effective_force_idr = force_idr || ctx->force_next_idr;
    ZbWinStatus st = ZB_WIN_ERR_ENCODER_UNAVAILABLE;
    switch (ctx->backend) {
        case ZB_WIN_BACKEND_NVENC:
            st = ctx->EncodeWithNvEnc(frame, effective_force_idr, mark_ltr_slot, cb, user_ctx);
            break;
        case ZB_WIN_BACKEND_AMF:
            st = ctx->EncodeWithAmf(frame, effective_force_idr, mark_ltr_slot, cb, user_ctx);
            break;
        case ZB_WIN_BACKEND_INTEL_VPL:
            st = ctx->EncodeWithIntelVpl(frame, effective_force_idr, cb, user_ctx);
            break;
        case ZB_WIN_BACKEND_MEDIA_FOUNDATION:
            st = ctx->EncodeWithMft(frame, effective_force_idr, cb, user_ctx);
            break;
        default:
            return ZB_WIN_ERR_ENCODER_UNAVAILABLE;
    }
    if (st == ZB_WIN_OK) {
        ctx->force_next_idr = false;
    } else if (ctx->IsDeviceRemovedOrReset()) {
        return ZB_WIN_ERR_DEVICE_LOST;
    }
    return st;
}

ZbWinStatus zb_win_encoder_set_bitrate(void* handle, uint32_t bitrate_kbps, uint32_t max_kbps) {
    if (handle == nullptr || bitrate_kbps == 0) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    auto* ctx = static_cast<ZbWinEncoderContext*>(handle);
    if (ctx->backend == ZB_WIN_BACKEND_SOFTWARE || !ctx->device) {
        return ZB_WIN_ERR_ENCODER_UNAVAILABLE;
    }
    if (ctx->IsDeviceRemovedOrReset()) {
        return ZB_WIN_ERR_DEVICE_LOST;
    }
    ctx->config.bitrate_kbps = bitrate_kbps;
    ctx->config.max_bitrate_kbps = std::max(bitrate_kbps, max_kbps);

    if (ctx->backend == ZB_WIN_BACKEND_NVENC && ctx->nv_encoder != nullptr &&
        ctx->nv_fn.nvEncReconfigureEncoder != nullptr) {
        ctx->PopulateNvEncConfig(ctx->config, ctx->nv_async_enabled, ctx->nv_split_encode_active);
        NV_ENC_RECONFIGURE_PARAMS rec{};
        rec.version = NvEncStructVersion(1);
        rec.reInitEncodeParams = ctx->nv_init;
        NVENCSTATUS st = ctx->nv_fn.nvEncReconfigureEncoder(ctx->nv_encoder, &rec);
        if (st == NV_ENC_ERR_DEVICE_REMOVED) {
            return ZB_WIN_ERR_DEVICE_LOST;
        }
        return (st == NV_ENC_SUCCESS) ? ZB_WIN_OK : ZB_WIN_ERR_INTERNAL;
    }

    if (ctx->backend == ZB_WIN_BACKEND_AMF && ctx->amf_encoder != nullptr) {
        const int64_t avg_bps = static_cast<int64_t>(ctx->config.bitrate_kbps) * 1000LL;
        const int64_t peak_bps = static_cast<int64_t>(ctx->config.max_bitrate_kbps) * 1000LL;
        if (ctx->config.codec == ZB_WIN_CODEC_H264) {
            (void)ctx->amf_encoder->SetProperty(L"TargetBitrate", AmfVarInt64(avg_bps));
            (void)ctx->amf_encoder->SetProperty(L"PeakBitrate", AmfVarInt64(peak_bps));
        } else if (ctx->config.codec == ZB_WIN_CODEC_AV1) {
            (void)ctx->amf_encoder->SetProperty(L"Av1TargetBitrate", AmfVarInt64(avg_bps));
            (void)ctx->amf_encoder->SetProperty(L"Av1PeakBitrate", AmfVarInt64(peak_bps));
        } else {
            (void)ctx->amf_encoder->SetProperty(L"HevcTargetBitrate", AmfVarInt64(avg_bps));
            (void)ctx->amf_encoder->SetProperty(L"HevcPeakBitrate", AmfVarInt64(peak_bps));
        }
        return ZB_WIN_OK;
    }

    if (ctx->backend == ZB_WIN_BACKEND_INTEL_VPL && ctx->vpl_session != nullptr &&
        ctx->vpl_enc_reset != nullptr) {
        ctx->PopulateVplParams(ctx->config);
        mfxStatus st = ctx->vpl_enc_reset(ctx->vpl_session, &ctx->vpl_param);
        if (st == MFX_ERR_DEVICE_LOST) {
            return ZB_WIN_ERR_DEVICE_LOST;
        }
        return (st >= MFX_ERR_NONE) ? ZB_WIN_OK : ZB_WIN_ERR_INTERNAL;
    }

    if (ctx->backend == ZB_WIN_BACKEND_MEDIA_FOUNDATION && ctx->mf_codec_api) {
        VARIANT v{};
        std::memset(&v, 0, sizeof(v));
        v.vt = VT_UI4;
        v.ulVal = ctx->config.bitrate_kbps * 1000u;
        (void)ctx->mf_codec_api->SetValue(&kCodecApiAvEncCommonMeanBitRate, &v);
        v.ulVal = ctx->config.max_bitrate_kbps * 1000u;
        (void)ctx->mf_codec_api->SetValue(&kCodecApiAvEncCommonMaxBitRate, &v);
        return ZB_WIN_OK;
    }

    return ZB_WIN_ERR_ENCODER_UNAVAILABLE;
}

ZbWinStatus zb_win_encoder_reconfigure(void* handle, const ZbWinEncoderConfig* config) {
    if (handle == nullptr || config == nullptr ||
        config->width == 0 || config->height == 0 || config->fps == 0 ||
        config->zero_reorder_delay == 0) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    auto* ctx = static_cast<ZbWinEncoderContext*>(handle);
    const bool device_lost = ctx->IsDeviceRemovedOrReset();
    const bool full_hot_reset_needed =
        device_lost ||
        ctx->config.width != config->width ||
        ctx->config.height != config->height ||
        ctx->config.codec != config->codec ||
        ctx->config.pixel_format != config->pixel_format ||
        ctx->config.enable_10bit != config->enable_10bit;

    ctx->config = *config;

    if (ctx->backend == ZB_WIN_BACKEND_NVENC && !full_hot_reset_needed &&
        ctx->nv_fn.nvEncReconfigureEncoder != nullptr) {
        ctx->PopulateNvEncConfig(*config, ctx->nv_async_enabled, ctx->nv_split_encode_active);
        NV_ENC_RECONFIGURE_PARAMS rec{};
        rec.version = NvEncStructVersion(1);
        rec.reInitEncodeParams = ctx->nv_init;
        rec.resetEncoder = 1;
        rec.forceIDR = 1;
        if (ctx->nv_fn.nvEncReconfigureEncoder(ctx->nv_encoder, &rec) == NV_ENC_SUCCESS) {
            ctx->force_next_idr = true;
            return ZB_WIN_OK;
        }
    }

    // Zero-leak hot rebuild (stops stale pipeline, releases all dirty GPU/codec objects,
    // re-runs strict hardware priority ladder, and forces first post-rebuild frame IDR).
    ctx->ShutdownAll();
    if (!ctx->TryInitHardwareLadder(*config)) {
        ctx->ShutdownAll();
        return ZB_WIN_ERR_ENCODER_UNAVAILABLE;
    }
    ctx->encode_seq = 0;
    ctx->force_next_idr = true;
    return ZB_WIN_OK;
}

void zb_win_encoder_destroy(void* handle) {
    if (handle == nullptr) {
        return;
    }
    auto* ctx = static_cast<ZbWinEncoderContext*>(handle);
    delete ctx;
}

}  // extern "C"

#else  // !_WIN32

extern "C" {

ZbWinStatus zb_win_encoder_create(
    const ZbWinEncoderConfig* config,
    ZbWinBackend* out_backend,
    void** out_handle
) {
    (void)config;
    if (out_backend != nullptr) {
        *out_backend = ZB_WIN_BACKEND_SOFTWARE;
    }
    if (out_handle != nullptr) {
        *out_handle = nullptr;
    }
    return ZB_WIN_ERR_UNSUPPORTED;
}

ZbWinStatus zb_win_encoder_encode(
    void* handle,
    const ZbWinCapturedFrame* frame,
    bool force_idr,
    int16_t mark_ltr_slot,
    ZbWinEncodedSliceCallback cb,
    void* user_ctx
) {
    (void)handle;
    (void)frame;
    (void)force_idr;
    (void)mark_ltr_slot;
    (void)cb;
    (void)user_ctx;
    return ZB_WIN_ERR_UNSUPPORTED;
}

ZbWinStatus zb_win_encoder_set_bitrate(void* handle, uint32_t bitrate_kbps, uint32_t max_kbps) {
    (void)handle;
    (void)bitrate_kbps;
    (void)max_kbps;
    return ZB_WIN_ERR_UNSUPPORTED;
}

ZbWinStatus zb_win_encoder_reconfigure(void* handle, const ZbWinEncoderConfig* config) {
    (void)handle;
    (void)config;
    return ZB_WIN_ERR_UNSUPPORTED;
}

void zb_win_encoder_destroy(void* handle) {
    (void)handle;
}

}  // extern "C"

#endif  // _WIN32
