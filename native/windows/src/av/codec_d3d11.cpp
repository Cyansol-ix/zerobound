#include "zb_av_internal.h"

#ifdef _WIN32

#include <algorithm>
#include <array>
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
// Encoder Context (NVENC Primary + MediaFoundation Hardware MFT Fallback)
// ============================================================================

struct ZbWinEncoderContext {
    ZbComScope com_scope{COINIT_MULTITHREADED};
    ZbWinEncoderConfig config{};
    ZbWinBackend backend = ZB_WIN_BACKEND_NVENC;

    // D3D11 device owned by the encoder
    ZbComPtr<ID3D11Device> device;
    ZbComPtr<ID3D11DeviceContext> context;
    uint64_t adapter_luid = 0;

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

    ~ZbWinEncoderContext() noexcept { ShutdownAll(); }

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

    void ShutdownAll() noexcept {
        ShutdownNvEnc();
        ShutdownMft();
        context.Reset();
        device.Reset();
    }

    HRESULT CreateD3D11DeviceForVendor(UINT preferred_vendor_id) noexcept {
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
        if (!chosen) {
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

    void PopulateNvEncConfig(const ZbWinEncoderConfig& cfg, bool async_mode) noexcept {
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

        const uint32_t slices = std::max<uint32_t>(1u, cfg.slice_count ? cfg.slice_count : 4u);
        const uint32_t ir_cnt = std::max<uint32_t>(1u, cfg.intra_refresh_frames ? cfg.intra_refresh_frames : 10u);
        const uint32_t ir_period = fps * 2u;
        const uint32_t chroma = (cfg.pixel_format == zb::win::av::kPixFmtYuv444) ? 3u : 1u;
        const uint32_t bit_depth_m8 = (cfg.enable_10bit || cfg.pixel_format == zb::win::av::kPixFmtP010) ? 2u : 0u;

        if (cfg.codec == ZB_WIN_CODEC_H264) {
            auto& h = nv_cfg.encodeCodecConfig.h264Config;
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
            a.numTileColumns = 2;
            a.numTileRows = std::max(1u, slices / 2u);
        } else {
            auto& hevc = nv_cfg.encodeCodecConfig.hevcConfig;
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

        if (FAILED(CreateD3D11DeviceForVendor(0x10DEu))) {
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

        PopulateNvEncConfig(cfg, true);
        NVENCSTATUS st = nv_fn.nvEncInitializeEncoder(nv_encoder, &nv_init);
        if (st != NV_ENC_SUCCESS) {
            // Fallback to synchronous completion if async event init is rejected by environment
            PopulateNvEncConfig(cfg, false);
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
        bs.size = 2u * 1024u * 1024u;
        if (nv_fn.nvEncCreateBitstreamBuffer(nv_encoder, &bs) != NV_ENC_SUCCESS ||
            bs.bitstreamBuffer == nullptr) {
            ShutdownNvEnc();
            return false;
        }
        nv_bitstream = bs.bitstreamBuffer;
        backend = ZB_WIN_BACKEND_NVENC;
        return true;
    }

    bool TryInitMftFallback(const ZbWinEncoderConfig& cfg) noexcept {
        if (!device) {
            if (FAILED(CreateD3D11DeviceForVendor(0))) {
                return false;
            }
        }

        mfplat_dll = LoadLibraryW(L"mfplat.dll");
        if (mfplat_dll == nullptr) {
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

    ZbWinStatus EncodeWithMft(
        const ZbWinCapturedFrame* frame,
        bool force_idr,
        ZbWinEncodedSliceCallback cb,
        void* user_ctx
    ) noexcept {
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
        config->width == 0 || config->height == 0 || config->fps == 0) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    *out_handle = nullptr;

    auto* ctx = new (std::nothrow) ZbWinEncoderContext();
    if (ctx == nullptr) {
        return ZB_WIN_ERR_OUT_OF_MEMORY;
    }
    ctx->config = *config;

    if (!ctx->TryInitNvEnc(*config)) {
        if (!ctx->TryInitMftFallback(*config)) {
            delete ctx;
            return ZB_WIN_ERR_ENCODER_UNAVAILABLE;
        }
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
    if (ctx->backend == ZB_WIN_BACKEND_NVENC) {
        return ctx->EncodeWithNvEnc(frame, force_idr, mark_ltr_slot, cb, user_ctx);
    }
    return ctx->EncodeWithMft(frame, force_idr, cb, user_ctx);
}

ZbWinStatus zb_win_encoder_set_bitrate(void* handle, uint32_t bitrate_kbps, uint32_t max_kbps) {
    if (handle == nullptr || bitrate_kbps == 0) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    auto* ctx = static_cast<ZbWinEncoderContext*>(handle);
    ctx->config.bitrate_kbps = bitrate_kbps;
    ctx->config.max_bitrate_kbps = std::max(bitrate_kbps, max_kbps);

    if (ctx->backend == ZB_WIN_BACKEND_NVENC && ctx->nv_encoder != nullptr &&
        ctx->nv_fn.nvEncReconfigureEncoder != nullptr) {
        ctx->PopulateNvEncConfig(ctx->config, ctx->nv_async_enabled);
        NV_ENC_RECONFIGURE_PARAMS rec{};
        rec.version = NvEncStructVersion(1);
        rec.reInitEncodeParams = ctx->nv_init;
        NVENCSTATUS st = ctx->nv_fn.nvEncReconfigureEncoder(ctx->nv_encoder, &rec);
        return (st == NV_ENC_SUCCESS) ? ZB_WIN_OK : ZB_WIN_ERR_INTERNAL;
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
        config->width == 0 || config->height == 0 || config->fps == 0) {
        return ZB_WIN_ERR_INVALID_ARG;
    }
    auto* ctx = static_cast<ZbWinEncoderContext*>(handle);
    const bool geometry_or_codec_changed =
        (ctx->config.width != config->width ||
         ctx->config.height != config->height ||
         ctx->config.codec != config->codec);

    ctx->config = *config;

    if (ctx->backend == ZB_WIN_BACKEND_NVENC && !geometry_or_codec_changed &&
        ctx->nv_fn.nvEncReconfigureEncoder != nullptr) {
        ctx->PopulateNvEncConfig(*config, ctx->nv_async_enabled);
        NV_ENC_RECONFIGURE_PARAMS rec{};
        rec.version = NvEncStructVersion(1);
        rec.reInitEncodeParams = ctx->nv_init;
        rec.resetEncoder = 1;
        rec.forceIDR = 1;
        if (ctx->nv_fn.nvEncReconfigureEncoder(ctx->nv_encoder, &rec) == NV_ENC_SUCCESS) {
            return ZB_WIN_OK;
        }
    }

    ctx->ShutdownAll();
    if (!ctx->TryInitNvEnc(*config) && !ctx->TryInitMftFallback(*config)) {
        return ZB_WIN_ERR_ENCODER_UNAVAILABLE;
    }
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
