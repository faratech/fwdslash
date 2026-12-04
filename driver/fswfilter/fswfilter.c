#include "fswfilter.h"

#define FSW_MAX_INTERACTIVE_SESSIONS 16u

//
//  Live port connections one session may hold: its broker, a restarted broker
//  whose predecessor has not disconnected yet, and short-lived availability
//  probes. The port admits that many for every session, and the cap is
//  enforced at connect time, so idle connections opened in one session can no
//  longer use up the port and lock other sessions' brokers out.
//
#define FSW_MAX_CONNECTIONS_PER_SESSION 4u
#define FSW_MAX_CONNECTIONS \
  (FSW_MAX_INTERACTIVE_SESSIONS * FSW_MAX_CONNECTIONS_PER_SESSION)

// The user-mode sender and lab harness assert these same v4 offsets.
C_ASSERT(FIELD_OFFSET(FSW_MAPPING_MESSAGE, Generation) == 16);
C_ASSERT(FIELD_OFFSET(FSW_MAPPING_MESSAGE, VolumeName) == 28);
C_ASSERT(FIELD_OFFSET(FSW_MAPPING_MESSAGE, Distributions) == 284);
C_ASSERT(sizeof(FSW_MAPPING_MESSAGE) == 8480);

typedef struct _FSW_CONNECTION_CONTEXT {
  PFLT_PORT ClientPort;
  ULONG SessionId;
  LUID LogonId;
  ULONG IntegrityLevel;
  ULONG SidLength;
  UCHAR Sid[SECURITY_MAX_SID_SIZE];
} FSW_CONNECTION_CONTEXT, *PFSW_CONNECTION_CONTEXT;

typedef struct _FSW_SESSION_MAPPINGS {
  PFSW_CONNECTION_CONTEXT Owner;
  ULONG SessionId;
  LUID LogonId;
  ULONG IntegrityLevel;
  ULONG SidLength;
  UCHAR Sid[SECURITY_MAX_SID_SIZE];
  ULONGLONG Generation;
  ULONG DistributionCount;
  WCHAR VolumeName[FSW_MAX_VOLUME_NAME];
  WCHAR Distributions[FSW_MAX_DISTRIBUTIONS][FSW_MAX_DISTRIBUTION_NAME];
} FSW_SESSION_MAPPINGS, *PFSW_SESSION_MAPPINGS;

//
//  Session and user identity of the requestor, captured from its primary
//  token in a single pass.  The SID array follows two ULONGs, so it is
//  4-byte aligned as SID requires; do not reorder the fields.
//
typedef struct _FSW_REQUESTOR_IDENTITY {
  ULONG SessionId;
  LUID LogonId;
  ULONG IntegrityLevel;
  ULONG SidLength;
  UCHAR Sid[SECURITY_MAX_SID_SIZE];
} FSW_REQUESTOR_IDENTITY, *PFSW_REQUESTOR_IDENTITY;

typedef struct _FSW_GLOBALS {
  PFLT_FILTER Filter;
  PFLT_PORT ServerPort;
  EX_PUSH_LOCK MappingsLock;
  //  Total distributions across all active slots; read lock-free on PreCreate
  //  to bail out immediately when no mappings are published.
  volatile LONG ActiveDistributionCount;
  FSW_SESSION_MAPPINGS Mappings[FSW_MAX_INTERACTIVE_SESSIONS];
  //  Every live connection, guarded by MappingsLock.
  PFSW_CONNECTION_CONTEXT Connections[FSW_MAX_CONNECTIONS];
} FSW_GLOBALS;

FSW_GLOBALS Globals;

DRIVER_INITIALIZE DriverEntry;
NTSTATUS FswUnload(_In_ FLT_FILTER_UNLOAD_FLAGS Flags);
NTSTATUS FswInstanceSetup(_In_ PCFLT_RELATED_OBJECTS FltObjects,
                          _In_ FLT_INSTANCE_SETUP_FLAGS Flags,
                          _In_ DEVICE_TYPE VolumeDeviceType,
                          _In_ FLT_FILESYSTEM_TYPE VolumeFilesystemType);
FLT_PREOP_CALLBACK_STATUS
FswPreCreate(_Inout_ PFLT_CALLBACK_DATA Data,
             _In_ PCFLT_RELATED_OBJECTS FltObjects,
             _Flt_CompletionContext_Outptr_ PVOID* CompletionContext);
NTSTATUS FswPortConnect(
    _In_ PFLT_PORT ClientPort,
    _In_opt_ PVOID ServerPortCookie,
    _In_reads_bytes_opt_(SizeOfContext) PVOID ConnectionContext,
    _In_ ULONG SizeOfContext,
    _Outptr_result_maybenull_ PVOID* ConnectionPortCookie);
VOID FswPortDisconnect(_In_opt_ PVOID ConnectionCookie);
NTSTATUS FswPortMessage(
    _In_opt_ PVOID PortCookie,
    _In_reads_bytes_opt_(InputBufferLength) PVOID InputBuffer,
    _In_ ULONG InputBufferLength,
    _Out_writes_bytes_to_opt_(OutputBufferLength, *ReturnOutputBufferLength)
        PVOID OutputBuffer,
    _In_ ULONG OutputBufferLength,
    _Out_ PULONG ReturnOutputBufferLength);

_Must_inspect_result_
_IRQL_requires_max_(PASSIVE_LEVEL)
static NTSTATUS FswQueryRequestorIdentity(
    _In_ PEPROCESS Process,
    _Out_ PFSW_REQUESTOR_IDENTITY Identity,
    _Out_ PBOOLEAN Eligible);
_Must_inspect_result_
_IRQL_requires_max_(APC_LEVEL)
static BOOLEAN FswIsValidDistributionName(
    _In_reads_(FSW_MAX_DISTRIBUTION_NAME) const WCHAR* Name);
_Must_inspect_result_
_IRQL_requires_max_(PASSIVE_LEVEL)
static BOOLEAN FswIsValidVolumeName(
    _In_reads_(FSW_MAX_VOLUME_NAME) const WCHAR* Name);
_IRQL_requires_max_(APC_LEVEL)
static VOID FswClearMappingsForOwner(_In_ PFSW_CONNECTION_CONTEXT Owner);
_Must_inspect_result_
_IRQL_requires_max_(APC_LEVEL)
static NTSTATUS FswRegisterConnection(_In_ PFSW_CONNECTION_CONTEXT Connection);
_IRQL_requires_max_(APC_LEVEL)
static VOID FswForgetConnection(_In_ PFSW_CONNECTION_CONTEXT Connection);
_Must_inspect_result_
_IRQL_requires_max_(PASSIVE_LEVEL)
static NTSTATUS FswBuildPortSecurityDescriptor(
    _Outptr_result_maybenull_ PSECURITY_DESCRIPTOR* Descriptor);
_Must_inspect_result_
_IRQL_requires_max_(PASSIVE_LEVEL)
static BOOLEAN FswSplitNamespace(_In_ PCUNICODE_STRING RelativeName,
                                 _Out_ PUNICODE_STRING Distribution,
                                 _Out_ PUNICODE_STRING Remainder);
_Must_inspect_result_
_IRQL_requires_max_(PASSIVE_LEVEL)
static BOOLEAN FswIsCandidateDistribution(
    _In_ PCUNICODE_STRING FirstComponent);
_Must_inspect_result_
_IRQL_requires_max_(PASSIVE_LEVEL)
static BOOLEAN FswOwnsDistribution(_In_ PFSW_REQUESTOR_IDENTITY Identity,
                                   _In_ PCUNICODE_STRING Volume,
                                   _In_ PCUNICODE_STRING FirstComponent);
_Must_inspect_result_
_IRQL_requires_max_(APC_LEVEL)
static NTSTATUS FswBuildTargetName(_In_ PCUNICODE_STRING Distribution,
                                   _In_ PCUNICODE_STRING Remainder,
                                   _Out_ PUNICODE_STRING TargetName);

CONST FLT_OPERATION_REGISTRATION Operations[] = {
    {IRP_MJ_CREATE, 0, FswPreCreate, NULL},
    {IRP_MJ_OPERATION_END}};

CONST FLT_REGISTRATION Registration = {
    sizeof(FLT_REGISTRATION), FLT_REGISTRATION_VERSION, 0, NULL, Operations,
    FswUnload, FswInstanceSetup, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
    NULL, NULL};

#ifdef ALLOC_PRAGMA
#pragma alloc_text(INIT, DriverEntry)
#pragma alloc_text(PAGE, FswUnload)
#pragma alloc_text(PAGE, FswInstanceSetup)
#pragma alloc_text(PAGE, FswPreCreate)
#pragma alloc_text(PAGE, FswPortConnect)
#pragma alloc_text(PAGE, FswPortDisconnect)
#pragma alloc_text(PAGE, FswPortMessage)
#pragma alloc_text(PAGE, FswQueryRequestorIdentity)
#pragma alloc_text(PAGE, FswIsValidDistributionName)
#pragma alloc_text(PAGE, FswIsValidVolumeName)
#pragma alloc_text(PAGE, FswClearMappingsForOwner)
#pragma alloc_text(PAGE, FswRegisterConnection)
#pragma alloc_text(PAGE, FswForgetConnection)
#pragma alloc_text(PAGE, FswBuildPortSecurityDescriptor)
#pragma alloc_text(PAGE, FswSplitNamespace)
#pragma alloc_text(PAGE, FswIsCandidateDistribution)
#pragma alloc_text(PAGE, FswOwnsDistribution)
#pragma alloc_text(PAGE, FswBuildTargetName)
#endif

//
//  Reads session id, user SID and integrity level from the requestor's
//  primary token in one reference, and only on a name that could match.
//
//  SeQueryInformationToken does not hand back a uniform shape.  Its
//  documented class table (ntifs.h / MS Learn) says:
//
//    * TokenUser yields a TOKEN_USER *structure* in a buffer the routine
//      allocates from paged pool and the caller must release with ExFreePool.
//    * TokenSessionId and TokenIntegrityLevel yield "a DWORD value (not a
//      pointer to it)" - the out-parameter *is* the value.  There is no
//      buffer to dereference, and none to free.
//    * TokenIsAppContainer is not on the supported list at all, so it returns
//      STATUS_INVALID_INFO_CLASS and never writes the out-parameter.
//
//  Treating all of them as pool-allocated pointers is what produced both
//  faults on this path: issue #36 (0x3B, dereferencing a session id of 0 as a
//  pointer) and issue #38 (0xC2 BAD_POOL_CALLER, freeing 0x3000 -
//  SECURITY_MANDATORY_HIGH_RID, the integrity value itself - as a buffer).
//  TokenUser is now the only class whose result is dereferenced or freed.
//
//  The AppContainer query is dropped rather than replaced.  No supported
//  class reports container state, and none is needed: an app container's
//  integrity level is always low, so the >= SECURITY_MANDATORY_MEDIUM_RID
//  test below already excludes every app container and every LPAC.
//
//  The returned status covers the identity only.  A token whose integrity
//  cannot be read is reported as *not* eligible while the identity still
//  succeeds, because FswPortConnect wants the identity and does not care
//  about eligibility.
//
_Must_inspect_result_
_IRQL_requires_max_(PASSIVE_LEVEL)
static NTSTATUS
FswQueryRequestorIdentity(_In_ PEPROCESS Process,
                          _Out_ PFSW_REQUESTOR_IDENTITY Identity,
                          _Out_ PBOOLEAN Eligible) {
  PACCESS_TOKEN token;
  PVOID userInformation = NULL;
  PVOID statisticsInformation = NULL;
  PVOID integrityInformation = NULL;
  PTOKEN_USER tokenUser;
  PTOKEN_STATISTICS tokenStatistics;
  ULONG sessionId = 0;
  ULONG integrityLevel;
  ULONG sidLength;
  NTSTATUS status;

  PAGED_CODE();
  RtlZeroMemory(Identity, sizeof(*Identity));
  *Eligible = FALSE;

  token = PsReferencePrimaryToken(Process);
  //  SeQuerySessionIdToken writes the session id into a caller-supplied ULONG,
  //  so there is no out-value to reinterpret.  The older
  //  SeQueryInformationToken(token, TokenSessionId, ...) path returned the
  //  session id *by value* in the out-parameter, which the old code read as a
  //  pointer - session 0 therefore faulted at address 0 (issue #36).
  status = SeQuerySessionIdToken(token, &sessionId);
  if (NT_SUCCESS(status)) {
    status = SeQueryInformationToken(token, TokenUser, &userInformation);
  }
  if (NT_SUCCESS(status)) {
    status = SeQueryInformationToken(token, TokenStatistics,
                                     &statisticsInformation);
  }
  if (NT_SUCCESS(status)) {
    if (userInformation == NULL || statisticsInformation == NULL) {
      status = STATUS_INVALID_SID;
    } else {
      tokenUser = (PTOKEN_USER)userInformation;
      tokenStatistics = (PTOKEN_STATISTICS)statisticsInformation;
      if (!RtlValidSid(tokenUser->User.Sid)) {
        status = STATUS_INVALID_SID;
      } else {
        sidLength = RtlLengthSid(tokenUser->User.Sid);
        if (sidLength > SECURITY_MAX_SID_SIZE) {
          status = STATUS_INVALID_SID;
        } else {
          Identity->SessionId = sessionId;
          Identity->LogonId = tokenStatistics->AuthenticationId;
          Identity->SidLength = sidLength;
          status = RtlCopySid(SECURITY_MAX_SID_SIZE, (PSID)Identity->Sid,
                              tokenUser->User.Sid);
        }
      }
    }
  }
  //
  //  TokenIntegrityLevel returns the mandatory RID by value; integrityInformation
  //  is that RID, not a TOKEN_MANDATORY_LABEL, and must be neither dereferenced
  //  nor freed.  Anything that does not fit the documented RID range is treated
  //  as unreadable - and therefore not eligible - rather than trusted, so a
  //  build that handed back a pointer here could not read as "above medium".
  //
  if (NT_SUCCESS(status) &&
      NT_SUCCESS(SeQueryInformationToken(token, TokenIntegrityLevel,
                                         &integrityInformation))) {
    integrityLevel = (ULONG)(ULONG_PTR)integrityInformation;
    if ((ULONG_PTR)integrityLevel == (ULONG_PTR)integrityInformation &&
        integrityLevel >= SECURITY_MANDATORY_MEDIUM_RID &&
        integrityLevel <= SECURITY_MANDATORY_PROTECTED_PROCESS_RID &&
        Identity->SessionId != 0) {
      Identity->IntegrityLevel = integrityLevel;
      *Eligible = TRUE;
    }
  }
  if (userInformation != NULL) {
    ExFreePool(userInformation);
  }
  if (statisticsInformation != NULL) {
    ExFreePool(statisticsInformation);
  }
  PsDereferencePrimaryToken(token);
  return status;
}

_Must_inspect_result_
_IRQL_requires_max_(APC_LEVEL)
static BOOLEAN
FswIsValidDistributionName(
    _In_reads_(FSW_MAX_DISTRIBUTION_NAME) const WCHAR* Name) {
  ULONG length = 0;

  PAGED_CODE();
  while (length < FSW_MAX_DISTRIBUTION_NAME &&
         Name[length] != UNICODE_NULL) {
    if (Name[length] == L'\\' || Name[length] == L'/' ||
        Name[length] == L':' || Name[length] < L' ') {
      return FALSE;
    }
    ++length;
  }
  if (length == 0 || length == FSW_MAX_DISTRIBUTION_NAME) {
    return FALSE;
  }
  if ((length == 1 && Name[0] == L'.') ||
      (length == 2 && Name[0] == L'.' && Name[1] == L'.')) {
    return FALSE;
  }
  return TRUE;
}

static VOID
FswUpdateActiveDistributionCountLocked(VOID) {
  LONG total = 0;
  for (ULONG index = 0; index < FSW_MAX_INTERACTIVE_SESSIONS; ++index) {
    if (Globals.Mappings[index].Owner != NULL) {
      total += (LONG)Globals.Mappings[index].DistributionCount;
    }
  }
  WriteRelease(&Globals.ActiveDistributionCount, total);
}

_IRQL_requires_max_(APC_LEVEL)
static VOID
FswClearMappingsForOwner(_In_ PFSW_CONNECTION_CONTEXT Owner) {
  PAGED_CODE();
  KeEnterCriticalRegion();
  ExAcquirePushLockExclusive(&Globals.MappingsLock);
  for (ULONG index = 0; index < FSW_MAX_INTERACTIVE_SESSIONS; ++index) {
    if (Globals.Mappings[index].Owner == Owner) {
      RtlZeroMemory(&Globals.Mappings[index],
                    sizeof(Globals.Mappings[index]));
      FswUpdateActiveDistributionCountLocked();
      break;
    }
  }
  ExReleasePushLockExclusive(&Globals.MappingsLock);
  KeLeaveCriticalRegion();
}

//
//  Admits a new connection unless its session already holds
//  FSW_MAX_CONNECTIONS_PER_SESSION live ones.
//
_Must_inspect_result_
_IRQL_requires_max_(APC_LEVEL)
static NTSTATUS
FswRegisterConnection(_In_ PFSW_CONNECTION_CONTEXT Connection) {
  PFSW_CONNECTION_CONTEXT* freeEntry = NULL;
  ULONG sessionConnections = 0;
  NTSTATUS status = STATUS_CONNECTION_COUNT_LIMIT;
  PAGED_CODE();
  KeEnterCriticalRegion();
  ExAcquirePushLockExclusive(&Globals.MappingsLock);
  for (ULONG index = 0; index < FSW_MAX_CONNECTIONS; ++index) {
    PFSW_CONNECTION_CONTEXT live = Globals.Connections[index];
    if (live == NULL) {
      if (freeEntry == NULL) {
        freeEntry = &Globals.Connections[index];
      }
    } else if (live->SessionId == Connection->SessionId) {
      ++sessionConnections;
    }
  }
  if (freeEntry != NULL &&
      sessionConnections < FSW_MAX_CONNECTIONS_PER_SESSION) {
    *freeEntry = Connection;
    status = STATUS_SUCCESS;
  }
  ExReleasePushLockExclusive(&Globals.MappingsLock);
  KeLeaveCriticalRegion();
  return status;
}

_IRQL_requires_max_(APC_LEVEL)
static VOID
FswForgetConnection(_In_ PFSW_CONNECTION_CONTEXT Connection) {
  PAGED_CODE();
  KeEnterCriticalRegion();
  ExAcquirePushLockExclusive(&Globals.MappingsLock);
  for (ULONG index = 0; index < FSW_MAX_CONNECTIONS; ++index) {
    if (Globals.Connections[index] == Connection) {
      Globals.Connections[index] = NULL;
      break;
    }
  }
  ExReleasePushLockExclusive(&Globals.MappingsLock);
  KeLeaveCriticalRegion();
}

_Must_inspect_result_
_IRQL_requires_max_(PASSIVE_LEVEL)
static NTSTATUS
FswBuildPortSecurityDescriptor(
    _Outptr_result_maybenull_ PSECURITY_DESCRIPTOR* Descriptor) {
  const ULONG aclSize = sizeof(ACL) +
      (sizeof(ACCESS_ALLOWED_ACE) - sizeof(ULONG) +
       RtlLengthSid(SeExports->SeLocalSystemSid)) +
      (sizeof(ACCESS_ALLOWED_ACE) - sizeof(ULONG) +
       RtlLengthSid(SeExports->SeAliasAdminsSid)) +
      (sizeof(ACCESS_ALLOWED_ACE) - sizeof(ULONG) +
       RtlLengthSid(SeExports->SeInteractiveSid));
  const ULONG totalSize = SECURITY_DESCRIPTOR_MIN_LENGTH + aclSize;
  PUCHAR memory;
  PACL acl;
  NTSTATUS status;

  PAGED_CODE();
  *Descriptor = NULL;
  memory = ExAllocatePool2(POOL_FLAG_PAGED, totalSize, FSW_POOL_TAG);
  if (memory == NULL) {
    return STATUS_INSUFFICIENT_RESOURCES;
  }
  RtlZeroMemory(memory, totalSize);
  *Descriptor = (PSECURITY_DESCRIPTOR)memory;
  acl = (PACL)(memory + SECURITY_DESCRIPTOR_MIN_LENGTH);
  status = RtlCreateSecurityDescriptor(*Descriptor,
                                       SECURITY_DESCRIPTOR_REVISION);
  if (NT_SUCCESS(status)) {
    status = RtlCreateAcl(acl, aclSize, ACL_REVISION);
  }
  if (NT_SUCCESS(status)) {
    status = RtlAddAccessAllowedAce(acl, ACL_REVISION, FLT_PORT_ALL_ACCESS,
                                    SeExports->SeLocalSystemSid);
  }
  if (NT_SUCCESS(status)) {
    status = RtlAddAccessAllowedAce(acl, ACL_REVISION, FLT_PORT_ALL_ACCESS,
                                    SeExports->SeAliasAdminsSid);
  }
  if (NT_SUCCESS(status)) {
    status = RtlAddAccessAllowedAce(acl, ACL_REVISION, FLT_PORT_ALL_ACCESS,
                                    SeExports->SeInteractiveSid);
  }
  if (NT_SUCCESS(status)) {
    status = RtlSetDaclSecurityDescriptor(*Descriptor, TRUE, acl, FALSE);
  }
  if (!NT_SUCCESS(status)) {
    ExFreePoolWithTag(memory, FSW_POOL_TAG);
    *Descriptor = NULL;
  }
  return status;
}

//
//  Splits a volume-relative name such as `\Ubuntu\etc\hosts` into its first
//  component (`Ubuntu`) and the remainder (`\etc\hosts`).  Purely textual: it
//  allocates nothing and takes no lock, and both outputs alias the caller's
//  buffer, so they are valid only while the name information is held.
//
//  Returns FALSE for an empty first component and for one longer than a
//  distribution name can be, which is the bound that keeps the comparison
//  below from ever looking at an over-long segment.  A name whose first
//  component carries a stream separator (`Ubuntu:zone`) is returned intact and
//  simply fails the comparison: FswIsValidDistributionName rejects `:` in a
//  registered name, so no stored name can ever match one.
//
//  A remainder made only of separators (`C:\Ubuntu\`) is flattened to empty so
//  the distribution root builds as `\??\UNC\wsl.localhost\Ubuntu` with no
//  trailing separator.
//
_Must_inspect_result_
_IRQL_requires_max_(PASSIVE_LEVEL)
static BOOLEAN
FswSplitNamespace(_In_ PCUNICODE_STRING RelativeName,
                  _Out_ PUNICODE_STRING Distribution,
                  _Out_ PUNICODE_STRING Remainder) {
  const UNICODE_STRING namespaceRoot = RTL_CONSTANT_STRING(FSW_NAMESPACE_ROOT);
  UNICODE_STRING body = *RelativeName;
  USHORT characterCount;
  USHORT index;

  PAGED_CODE();
  RtlZeroMemory(Distribution, sizeof(*Distribution));
  RtlZeroMemory(Remainder, sizeof(*Remainder));

  while (body.Length >= sizeof(WCHAR) && body.Buffer != NULL &&
         body.Buffer[0] == L'\\') {
    body.Buffer += 1;
    body.Length -= sizeof(WCHAR);
    body.MaximumLength = body.Length;
  }
  if (body.Length == 0 || body.Buffer == NULL) {
    return FALSE;
  }
  characterCount = (USHORT)(body.Length / sizeof(WCHAR));
  for (index = 0; index < characterCount; ++index) {
    if (body.Buffer[index] == L'\\') {
      break;
    }
  }
  if (index == 0) {
    return FALSE;
  }
  {
    UNICODE_STRING component;
    component.Buffer = body.Buffer;
    component.Length = (USHORT)(index * sizeof(WCHAR));
    component.MaximumLength = component.Length;
    if (!RtlEqualUnicodeString(&component, &namespaceRoot, TRUE)) {
      return FALSE;
    }
  }
  body.Buffer += index;
  body.Length -= (USHORT)(index * sizeof(WCHAR));
  body.MaximumLength = body.Length;
  while (body.Length >= sizeof(WCHAR) && body.Buffer[0] == L'\\') {
    body.Buffer += 1;
    body.Length -= sizeof(WCHAR);
    body.MaximumLength = body.Length;
  }
  if (body.Length == 0) {
    return FALSE;
  }
  characterCount = (USHORT)(body.Length / sizeof(WCHAR));
  for (index = 0; index < characterCount; ++index) {
    if (body.Buffer[index] == L'\\') {
      break;
    }
  }
  if (index == 0 || (ULONG)index > (FSW_MAX_DISTRIBUTION_NAME - 1u)) {
    return FALSE;
  }
  Distribution->Buffer = body.Buffer;
  Distribution->Length = (USHORT)(index * sizeof(WCHAR));
  Distribution->MaximumLength = Distribution->Length;

  Remainder->Buffer = body.Buffer + index;
  Remainder->Length = (USHORT)(body.Length - Distribution->Length);
  Remainder->MaximumLength = Remainder->Length;
  characterCount = (USHORT)(Remainder->Length / sizeof(WCHAR));
  for (index = 0; index < characterCount; ++index) {
    if (Remainder->Buffer[index] != L'\\') {
      return TRUE;
    }
  }
  Remainder->Length = 0;
  Remainder->MaximumLength = 0;
  return TRUE;
}

//
//  Cheap gate on the create path: does this component match a distribution in
//  any occupied slot, regardless of owner?  One RtlEqualUnicodeString per
//  registered name under the shared lock, no allocation and no token work.
//  With no broker connected every slot is empty and this is a bounded scan of
//  16 NULL owners.  A hit is only a candidate; FswOwnsDistribution then does
//  the real per-(session, SID) lookup.
//
_Must_inspect_result_
_IRQL_requires_max_(PASSIVE_LEVEL)
static BOOLEAN
FswIsCandidateDistribution(_In_ PCUNICODE_STRING FirstComponent) {
  BOOLEAN candidate = FALSE;

  PAGED_CODE();
  KeEnterCriticalRegion();
  ExAcquirePushLockShared(&Globals.MappingsLock);
  for (ULONG slotIndex = 0;
       !candidate && slotIndex < FSW_MAX_INTERACTIVE_SESSIONS; ++slotIndex) {
    PFSW_SESSION_MAPPINGS slot = &Globals.Mappings[slotIndex];
    if (slot->Owner == NULL) {
      continue;
    }
    for (ULONG index = 0; index < slot->DistributionCount; ++index) {
      UNICODE_STRING name;
      RtlInitUnicodeString(&name, slot->Distributions[index]);
      if (RtlEqualUnicodeString(&name, FirstComponent, TRUE)) {
        candidate = TRUE;
        break;
      }
    }
  }
  ExReleasePushLockShared(&Globals.MappingsLock);
  KeLeaveCriticalRegion();
  return candidate;
}

_Must_inspect_result_
_IRQL_requires_max_(PASSIVE_LEVEL)
static BOOLEAN
FswIsValidVolumeName(_In_reads_(FSW_MAX_VOLUME_NAME) const WCHAR* Name) {
  const UNICODE_STRING prefix = RTL_CONSTANT_STRING(L"\\Device\\");
  UNICODE_STRING suppliedPrefix;
  const ULONG prefixChars = prefix.Length / sizeof(WCHAR);

  PAGED_CODE();
  suppliedPrefix.Buffer = (PWCHAR)Name;
  suppliedPrefix.Length = prefix.Length;
  suppliedPrefix.MaximumLength = prefix.Length;
  if (!RtlEqualUnicodeString(&prefix, &suppliedPrefix, TRUE)) {
    return FALSE;
  }
  for (ULONG index = prefixChars; index < FSW_MAX_VOLUME_NAME; ++index) {
    if (Name[index] == L'\0') {
      return index > prefixChars;
    }
    if (Name[index] < L' ' || Name[index] == L'\\' ||
        Name[index] == L'/' || Name[index] == L':') {
      return FALSE;
    }
  }
  return FALSE;
}

_Must_inspect_result_
_IRQL_requires_max_(PASSIVE_LEVEL)
static BOOLEAN
FswOwnsDistribution(_In_ PFSW_REQUESTOR_IDENTITY Identity,
                    _In_ PCUNICODE_STRING Volume,
                    _In_ PCUNICODE_STRING FirstComponent) {
  BOOLEAN found = FALSE;

  PAGED_CODE();
  KeEnterCriticalRegion();
  ExAcquirePushLockShared(&Globals.MappingsLock);
  for (ULONG slotIndex = 0; slotIndex < FSW_MAX_INTERACTIVE_SESSIONS;
       ++slotIndex) {
    PFSW_SESSION_MAPPINGS slot = &Globals.Mappings[slotIndex];
    if (slot->Owner == NULL || slot->SessionId != Identity->SessionId ||
        slot->LogonId.LowPart != Identity->LogonId.LowPart ||
        slot->LogonId.HighPart != Identity->LogonId.HighPart ||
        slot->IntegrityLevel != Identity->IntegrityLevel ||
        slot->SidLength != Identity->SidLength ||
        !RtlEqualSid((PSID)slot->Sid, (PSID)Identity->Sid)) {
      continue;
    }
    UNICODE_STRING mappedVolume;
    RtlInitUnicodeString(&mappedVolume, slot->VolumeName);
    if (!RtlEqualUnicodeString(&mappedVolume, Volume, TRUE)) {
      break;
    }
    for (ULONG index = 0; index < slot->DistributionCount; ++index) {
      UNICODE_STRING name;
      RtlInitUnicodeString(&name, slot->Distributions[index]);
      if (RtlEqualUnicodeString(&name, FirstComponent, TRUE)) {
        found = TRUE;
        break;
      }
    }
    break;
  }
  ExReleasePushLockShared(&Globals.MappingsLock);
  KeLeaveCriticalRegion();
  return found;
}

_Must_inspect_result_
_IRQL_requires_max_(APC_LEVEL)
static NTSTATUS
FswBuildTargetName(_In_ PCUNICODE_STRING Distribution,
                   _In_ PCUNICODE_STRING Remainder,
                   _Out_ PUNICODE_STRING TargetName) {
  const UNICODE_STRING prefix =
      RTL_CONSTANT_STRING(L"\\GLOBAL??\\UNC\\wsl.localhost\\");
  const ULONG required = prefix.Length + Distribution->Length +
                         Remainder->Length + sizeof(WCHAR);

  PAGED_CODE();
  RtlZeroMemory(TargetName, sizeof(*TargetName));
  if (required > MAXUSHORT) {
    return STATUS_NAME_TOO_LONG;
  }
  TargetName->Buffer = ExAllocatePool2(POOL_FLAG_PAGED, required,
                                       FSW_POOL_TAG);
  if (TargetName->Buffer == NULL) {
    return STATUS_INSUFFICIENT_RESOURCES;
  }
  TargetName->Length = 0;
  TargetName->MaximumLength = (USHORT)required;
  RtlAppendUnicodeStringToString(TargetName, &prefix);
  RtlAppendUnicodeStringToString(TargetName, Distribution);
  RtlAppendUnicodeStringToString(TargetName, Remainder);
  TargetName->Buffer[TargetName->Length / sizeof(WCHAR)] = UNICODE_NULL;
  return STATUS_SUCCESS;
}

NTSTATUS
FswInstanceSetup(_In_ PCFLT_RELATED_OBJECTS FltObjects,
                 _In_ FLT_INSTANCE_SETUP_FLAGS Flags,
                 _In_ DEVICE_TYPE VolumeDeviceType,
                 _In_ FLT_FILESYSTEM_TYPE VolumeFilesystemType) {
  UNREFERENCED_PARAMETER(FltObjects);
  UNREFERENCED_PARAMETER(Flags);
  UNREFERENCED_PARAMETER(VolumeFilesystemType);
  PAGED_CODE();
  return VolumeDeviceType == FILE_DEVICE_DISK_FILE_SYSTEM
             ? STATUS_SUCCESS
             : STATUS_FLT_DO_NOT_ATTACH;
}

//
//  Fail-open review.  Redirection is a convenience; a filter that fails a
//  create is a filter that breaks the machine.  Every exit below other than
//  the final one leaves the create exactly as the caller issued it, and
//  releases everything it took.  The complete list of fail-open points, in
//  the order they are reached:
//
//    1. not an IRP-based create, kernel-mode requestor, or IRQL above
//       PASSIVE_LEVEL                                    -> pass through
//    2. paging-file open, volume open, or open-by-file-id
//                                                        -> pass through
//       A target-directory open (SL_OPEN_TARGET_DIRECTORY, the IRP-level
//       spelling of the rename/hard-link "FILE_OPEN_TARGET_DIRECTORY" create)
//       is deliberately NOT on this list; see the note below.
//    3. relative open (RelatedFileObject != NULL).  STATUS_REPARSE hands the
//       object manager an absolute `\??\UNC\...` name, but a relative open
//       re-parses it against the related object, which yields a nonsense path.
//       Win32 CreateFileW never issues one; only NtCreateFile with
//       RootDirectory does                               -> pass through
//    4. FltGetFileNameInformation failure (name not available in pre-create,
//       for instance during a low-resource or reentrant open)
//                                                        -> pass through
//    5. FltParseFileNameInformation failure, or a name with no volume-relative
//       part                              -> release name info, pass through
//    6. an empty or over-long first component
//                                         -> release name info, pass through
//    7. no distribution in any slot matches the first component
//                                         -> release name info, pass through
//    8. requestor process unavailable, token query failure, or a requestor
//       that is not eligible (integrity below medium, AppContainer,
//       session 0)                        -> release name info, pass through
//    9. no mapping for this exact (session, SID)
//                                         -> release name info, pass through
//   10. target-name allocation failure, name too long, or
//       IoReplaceFileObjectName failure   -> release everything, pass through
//
//  There are no assertions here on purpose: an assertion is a bugcheck on a
//  checked build, and none of the conditions above is a driver bug.  Nothing
//  on this path logs, and no path text ever leaves kernel memory.
//
//  Target-directory opens (issue #40).  A rename or hard link is two IRPs: the
//  I/O manager first issues a create carrying SL_OPEN_TARGET_DIRECTORY for the
//  target, then a set-information (FileRenameInformation / FileLinkInformation)
//  on the source file object naming that opened parent.  The name on that
//  create is the FULL target path - the "give me the parent" semantics live in
//  the flag, which is part of the create parameters and survives a reparse - so
//  the open is run through exactly the pipeline an ordinary create takes.  This
//  filter used to exclude it, which left the target parent resolving against
//  the native C:\<distro> while the source lived on the redirected volume, and
//  every rename or link through the alias failed with directory-not-found.
//
//  It cannot produce a cross-volume rename: source and target go through the
//  same first-component, identity and eligibility gate on the same create path,
//  so a target under a distribution the caller owns is redirected exactly when
//  its source was, and both file objects land on the same \Device\Mup volume.
//  A target under a name that does NOT match (or a caller that is not eligible)
//  is left alone and the filesystem returns STATUS_NOT_SAME_DEVICE - the honest
//  answer, since the alias really is a different volume, and the answer callers
//  such as MoveFileEx already handle by copy-and-delete.
//
//  It cannot loop, either: the replacement name is \??\UNC\wsl.localhost\...,
//  which resolves onto \Device\Mup, and FswInstanceSetup attaches only to
//  FILE_DEVICE_DISK_FILE_SYSTEM volumes, so the filter has no instance on the
//  path the reparse lands on and never sees the re-issued create.  Phase a of
//  tools/Test-Driver.ps1 asserts that attach set directly.
//
FLT_PREOP_CALLBACK_STATUS
FswPreCreate(_Inout_ PFLT_CALLBACK_DATA Data,
             _In_ PCFLT_RELATED_OBJECTS FltObjects,
             _Flt_CompletionContext_Outptr_ PVOID* CompletionContext) {
  PFLT_FILE_NAME_INFORMATION nameInfo = NULL;
  UNICODE_STRING relativeName;
  UNICODE_STRING firstComponent;
  UNICODE_STRING remainder;
  UNICODE_STRING targetName;
  FSW_REQUESTOR_IDENTITY identity;
  BOOLEAN eligible = FALSE;
  PEPROCESS process;
  PFILE_OBJECT fileObject;
  NTSTATUS status;

  UNREFERENCED_PARAMETER(FltObjects);
  UNREFERENCED_PARAMETER(CompletionContext);

  PAGED_CODE();

  //
  //  Stage 1 - constant-cost rejects.  Nothing here allocates or takes a
  //  lock, so the overwhelming majority of creates on the machine leave the
  //  filter within a handful of instructions.
  //
  if (ReadNoFence(&Globals.ActiveDistributionCount) == 0 ||
      !FLT_IS_IRP_OPERATION(Data) || Data->RequestorMode != UserMode ||
      KeGetCurrentIrql() != PASSIVE_LEVEL ||
      FlagOn(Data->Iopb->OperationFlags, SL_OPEN_PAGING_FILE) ||
      FlagOn(Data->Iopb->Parameters.Create.Options, FILE_OPEN_BY_FILE_ID)) {
    return FLT_PREOP_SUCCESS_NO_CALLBACK;
  }
  fileObject = Data->Iopb->TargetFileObject;
  if (fileObject == NULL || fileObject->RelatedFileObject != NULL ||
      FlagOn(fileObject->Flags, FO_VOLUME_OPEN)) {
    return FLT_PREOP_SUCCESS_NO_CALLBACK;
  }
  //
  //  Because RelatedFileObject is NULL, FileName is already volume-relative.
  //  Split the namespace prefix before calling FltGetFileNameInformation so
  //  non-\fwdslash\ opens never pay for a FltMgr name query.
  //
  if (!FswSplitNamespace(&fileObject->FileName, &firstComponent, &remainder) ||
      !FswIsCandidateDistribution(&firstComponent)) {
    return FLT_PREOP_SUCCESS_NO_CALLBACK;
  }

  //
  //  Stage 2 - the name.  Only paths that already matched `\fwdslash\<distro>`
  //  reach FltGetFileNameInformation to obtain the canonical volume name and
  //  re-validate the parsed volume-relative name.
  //
  status = FltGetFileNameInformation(Data,
                                     FLT_FILE_NAME_OPENED |
                                         FLT_FILE_NAME_QUERY_DEFAULT,
                                     &nameInfo);
  if (!NT_SUCCESS(status)) {
    return FLT_PREOP_SUCCESS_NO_CALLBACK;
  }
  status = FltParseFileNameInformation(nameInfo);
  if (!NT_SUCCESS(status) || nameInfo->Volume.Length >= nameInfo->Name.Length) {
    FltReleaseFileNameInformation(nameInfo);
    return FLT_PREOP_SUCCESS_NO_CALLBACK;
  }
  relativeName.Buffer =
      nameInfo->Name.Buffer + nameInfo->Volume.Length / sizeof(WCHAR);
  relativeName.Length = nameInfo->Name.Length - nameInfo->Volume.Length;
  relativeName.MaximumLength = relativeName.Length;
  if (!FswSplitNamespace(&relativeName, &firstComponent, &remainder) ||
      !FswIsCandidateDistribution(&firstComponent)) {
    FltReleaseFileNameInformation(nameInfo);
    return FLT_PREOP_SUCCESS_NO_CALLBACK;
  }

  //
  //  Stage 3 - identity.  Only a name that could belong to some session's
  //  mapping pays for this, and it is a single token reference.
  //
  process = FltGetRequestorProcess(Data);
  if (process == NULL ||
      !NT_SUCCESS(FswQueryRequestorIdentity(process, &identity, &eligible)) ||
      !eligible ||
      !FswOwnsDistribution(&identity, &nameInfo->Volume, &firstComponent)) {
    FltReleaseFileNameInformation(nameInfo);
    return FLT_PREOP_SUCCESS_NO_CALLBACK;
  }

  //
  //  Stage 4 - rewrite.  An empty remainder is the distribution root and
  //  produces `\GLOBAL??\UNC\wsl.localhost\<distro>` with no trailing
  //  separator.
  //
  status = FswBuildTargetName(&firstComponent, &remainder, &targetName);
  if (NT_SUCCESS(status)) {
    status = IoReplaceFileObjectName(fileObject,
                                     targetName.Buffer, targetName.Length);
    ExFreePoolWithTag(targetName.Buffer, FSW_POOL_TAG);
  }
  FltReleaseFileNameInformation(nameInfo);
  if (!NT_SUCCESS(status)) {
    return FLT_PREOP_SUCCESS_NO_CALLBACK;
  }
  Data->IoStatus.Status = STATUS_REPARSE;
  Data->IoStatus.Information = IO_REPARSE;
  FltSetCallbackDataDirty(Data);
  return FLT_PREOP_COMPLETE;
}

NTSTATUS
FswPortConnect(_In_ PFLT_PORT ClientPort,
               _In_opt_ PVOID ServerPortCookie,
               _In_reads_bytes_opt_(SizeOfContext) PVOID ConnectionContext,
               _In_ ULONG SizeOfContext,
               _Outptr_result_maybenull_ PVOID* ConnectionPortCookie) {
  PFSW_CONNECTION_CONTEXT context;
  FSW_REQUESTOR_IDENTITY identity;
  BOOLEAN eligible = FALSE;
  NTSTATUS status;
  UNREFERENCED_PARAMETER(ServerPortCookie);
  UNREFERENCED_PARAMETER(ConnectionContext);
  UNREFERENCED_PARAMETER(SizeOfContext);
  PAGED_CODE();

  *ConnectionPortCookie = NULL;
  context = ExAllocatePool2(POOL_FLAG_PAGED, sizeof(*context), FSW_POOL_TAG);
  if (context == NULL) {
    return STATUS_INSUFFICIENT_RESOURCES;
  }
  RtlZeroMemory(context, sizeof(*context));
  context->ClientPort = ClientPort;
  //
  //  A low-integrity controller cannot publish mappings. The token-derived
  //  identity is copied into its slot, and the create path requires the same
  //  session, logon identity, and integrity level.
  //
  status = FswQueryRequestorIdentity(PsGetCurrentProcess(), &identity,
                                     &eligible);
  if (!NT_SUCCESS(status) || !eligible || identity.SessionId == 0) {
    ExFreePoolWithTag(context, FSW_POOL_TAG);
    return NT_SUCCESS(status) ? STATUS_ACCESS_DENIED : status;
  }
  context->SessionId = identity.SessionId;
  context->LogonId = identity.LogonId;
  context->IntegrityLevel = identity.IntegrityLevel;
  context->SidLength = identity.SidLength;
  RtlCopyMemory(context->Sid, identity.Sid, identity.SidLength);
  status = FswRegisterConnection(context);
  if (!NT_SUCCESS(status)) {
    ExFreePoolWithTag(context, FSW_POOL_TAG);
    return status;
  }
  *ConnectionPortCookie = context;
  return STATUS_SUCCESS;
}

VOID
FswPortDisconnect(_In_opt_ PVOID ConnectionCookie) {
  PFSW_CONNECTION_CONTEXT context =
      (PFSW_CONNECTION_CONTEXT)ConnectionCookie;
  PAGED_CODE();
  if (context == NULL) {
    return;
  }
  FswClearMappingsForOwner(context);
  FswForgetConnection(context);
  FltCloseClientPort(Globals.Filter, &context->ClientPort);
  ExFreePoolWithTag(context, FSW_POOL_TAG);
}

//
//  Port message handler.
//
//  InputBuffer and OutputBuffer are raw user-mode pointers owned by the
//  caller for the duration of FilterSendMessage.  The message is therefore
//  probed and copied into pool once, and every check below reads the copy:
//  validating DistributionCount in user memory and then reading it again to
//  bound a copy is a double fetch the caller controls.  The capture also
//  keeps a paged-out user page from faulting while the push lock is held.
//
//  Ping replies with the driver's protocol version when the caller supplies at
//  least a ULONG of output buffer, and succeeds either way; a caller that
//  passes no output buffer (every caller today) sees exactly the old
//  behaviour.
//
NTSTATUS
FswPortMessage(_In_opt_ PVOID PortCookie,
               _In_reads_bytes_opt_(InputBufferLength) PVOID InputBuffer,
               _In_ ULONG InputBufferLength,
               _Out_writes_bytes_to_opt_(OutputBufferLength,
                                         *ReturnOutputBufferLength)
                   PVOID OutputBuffer,
               _In_ ULONG OutputBufferLength,
               _Out_ PULONG ReturnOutputBufferLength) {
  PFSW_CONNECTION_CONTEXT context = (PFSW_CONNECTION_CONTEXT)PortCookie;
  PFSW_MAPPING_MESSAGE message;
  PFSW_SESSION_MAPPINGS slot = NULL;
  PFSW_SESSION_MAPPINGS ownSlot = NULL;
  PFSW_SESSION_MAPPINGS identitySlot = NULL;
  PFSW_SESSION_MAPPINGS freeSlot = NULL;
  NTSTATUS status = STATUS_SUCCESS;
  PAGED_CODE();

  *ReturnOutputBufferLength = 0;
  if (context == NULL || InputBuffer == NULL ||
      InputBufferLength != sizeof(FSW_MAPPING_MESSAGE)) {
    return STATUS_INFO_LENGTH_MISMATCH;
  }
  message = ExAllocatePool2(POOL_FLAG_PAGED, sizeof(FSW_MAPPING_MESSAGE),
                            FSW_POOL_TAG);
  if (message == NULL) {
    return STATUS_INSUFFICIENT_RESOURCES;
  }
  __try {
    ProbeForRead(InputBuffer, sizeof(FSW_MAPPING_MESSAGE), sizeof(UCHAR));
    RtlCopyMemory(message, InputBuffer, sizeof(FSW_MAPPING_MESSAGE));
  } __except (EXCEPTION_EXECUTE_HANDLER) {
    ExFreePoolWithTag(message, FSW_POOL_TAG);
    return STATUS_INVALID_USER_BUFFER;
  }

  if (message->Version != FSW_PROTOCOL_VERSION ||
      message->Size != sizeof(FSW_MAPPING_MESSAGE) || message->Reserved != 0 ||
      message->DistributionCount > FSW_MAX_DISTRIBUTIONS) {
    ExFreePoolWithTag(message, FSW_POOL_TAG);
    return STATUS_INVALID_PARAMETER;
  }
  if (message->Operation == FswOperationPing) {
    if (OutputBuffer != NULL && OutputBufferLength >= sizeof(ULONG)) {
      const ULONG protocolVersion = FSW_PROTOCOL_VERSION;
      __try {
        //
        //  Byte alignment, and a copy rather than a store: the caller owns
        //  this buffer and nothing requires it to be ULONG-aligned.
        //
        ProbeForWrite(OutputBuffer, sizeof(ULONG), sizeof(UCHAR));
        RtlCopyMemory(OutputBuffer, &protocolVersion, sizeof(ULONG));
        *ReturnOutputBufferLength = sizeof(ULONG);
      } __except (EXCEPTION_EXECUTE_HANDLER) {
        *ReturnOutputBufferLength = 0;
        ExFreePoolWithTag(message, FSW_POOL_TAG);
        return STATUS_INVALID_USER_BUFFER;
      }
    }
    ExFreePoolWithTag(message, FSW_POOL_TAG);
    return STATUS_SUCCESS;
  }
  if (message->Operation != FswOperationReplaceMappings &&
      message->Operation != FswOperationClearMappings) {
    ExFreePoolWithTag(message, FSW_POOL_TAG);
    return STATUS_INVALID_PARAMETER;
  }
  if (message->Operation == FswOperationReplaceMappings &&
      !FswIsValidVolumeName(message->VolumeName)) {
    ExFreePoolWithTag(message, FSW_POOL_TAG);
    return STATUS_INVALID_PARAMETER;
  }
  for (ULONG index = 0; index < message->DistributionCount; ++index) {
    if (!FswIsValidDistributionName(message->Distributions[index])) {
      ExFreePoolWithTag(message, FSW_POOL_TAG);
      return STATUS_INVALID_PARAMETER;
    }
  }

  KeEnterCriticalRegion();
  ExAcquirePushLockExclusive(&Globals.MappingsLock);
  //
  //  One slot per active (session, logon, SID, integrity) controller. A second
  //  live port with the same identity cannot take over the first controller's
  //  mappings and must wait for its disconnect callback to clear the slot.
  //
  for (ULONG index = 0; index < FSW_MAX_INTERACTIVE_SESSIONS; ++index) {
    PFSW_SESSION_MAPPINGS candidate = &Globals.Mappings[index];
    if (candidate->Owner == context) {
      ownSlot = candidate;
      break;
    }
    if (candidate->Owner == NULL) {
      if (freeSlot == NULL) {
        freeSlot = candidate;
      }
    } else if (identitySlot == NULL &&
               candidate->SessionId == context->SessionId &&
               candidate->LogonId.LowPart == context->LogonId.LowPart &&
               candidate->LogonId.HighPart == context->LogonId.HighPart &&
               candidate->IntegrityLevel == context->IntegrityLevel &&
               candidate->SidLength == context->SidLength &&
               RtlEqualSid((PSID)candidate->Sid, (PSID)context->Sid)) {
      identitySlot = candidate;
    }
  }
  if (ownSlot != NULL) {
    slot = ownSlot;
  } else if (identitySlot != NULL) {
    status = STATUS_SHARING_VIOLATION;
  } else if (message->Operation == FswOperationClearMappings) {
    status = STATUS_NOT_FOUND;
  } else {
    slot = freeSlot;
  }
  if (NT_SUCCESS(status) && slot == NULL) {
    status = STATUS_INSUFFICIENT_RESOURCES;
  } else if (NT_SUCCESS(status) && ownSlot != NULL &&
             message->Generation < slot->Generation) {
    //
    //  Monotonic only against the same owner.  A new broker process restarts
    //  its GetTickCount64 generation from the same clock, so a takeover
    //  legitimately resets it and only a regression from the identical
    //  connection is a stale message.
    //
    status = STATUS_REVISION_MISMATCH;
  } else if (NT_SUCCESS(status) && message->Operation == FswOperationClearMappings) {
    RtlZeroMemory(slot, sizeof(*slot));
    FswUpdateActiveDistributionCountLocked();
  } else if (NT_SUCCESS(status)) {
    RtlZeroMemory(slot, sizeof(*slot));
    slot->Owner = context;
    slot->SessionId = context->SessionId;
    slot->LogonId = context->LogonId;
    slot->IntegrityLevel = context->IntegrityLevel;
    slot->SidLength = context->SidLength;
    RtlCopyMemory(slot->Sid, context->Sid, context->SidLength);
    slot->Generation = message->Generation;
    slot->DistributionCount = message->DistributionCount;
    RtlCopyMemory(slot->VolumeName, message->VolumeName,
                  sizeof(slot->VolumeName));
    //
    //  Only the validated prefix is stored, so every name the create path can
    //  read is known to be NUL-terminated inside its array.
    //
    RtlCopyMemory(slot->Distributions, message->Distributions,
                  message->DistributionCount *
                      sizeof(message->Distributions[0]));
    FswUpdateActiveDistributionCountLocked();
  }
  ExReleasePushLockExclusive(&Globals.MappingsLock);
  KeLeaveCriticalRegion();
  ExFreePoolWithTag(message, FSW_POOL_TAG);
  return status;
}

NTSTATUS
FswUnload(_In_ FLT_FILTER_UNLOAD_FLAGS Flags) {
  UNREFERENCED_PARAMETER(Flags);
  PAGED_CODE();
  FltCloseCommunicationPort(Globals.ServerPort);
  FltUnregisterFilter(Globals.Filter);
  return STATUS_SUCCESS;
}

NTSTATUS
DriverEntry(_In_ PDRIVER_OBJECT DriverObject,
            _In_ PUNICODE_STRING RegistryPath) {
  NTSTATUS status;
  PSECURITY_DESCRIPTOR securityDescriptor = NULL;
  OBJECT_ATTRIBUTES attributes;
  UNICODE_STRING portName = RTL_CONSTANT_STRING(FSW_FILTER_PORT_NAME);
  UNREFERENCED_PARAMETER(RegistryPath);

  RtlZeroMemory(&Globals, sizeof(Globals));
  ExInitializePushLock(&Globals.MappingsLock);
  status = FltRegisterFilter(DriverObject, &Registration, &Globals.Filter);
  if (!NT_SUCCESS(status)) {
    return status;
  }
  status = FswBuildPortSecurityDescriptor(&securityDescriptor);
  if (!NT_SUCCESS(status)) {
    FltUnregisterFilter(Globals.Filter);
    return status;
  }
  InitializeObjectAttributes(&attributes, &portName,
                             OBJ_KERNEL_HANDLE | OBJ_CASE_INSENSITIVE, NULL,
                             securityDescriptor);
  status = FltCreateCommunicationPort(
      Globals.Filter, &Globals.ServerPort, &attributes, NULL, FswPortConnect,
      FswPortDisconnect, FswPortMessage, FSW_MAX_CONNECTIONS);
  ExFreePoolWithTag(securityDescriptor, FSW_POOL_TAG);
  if (!NT_SUCCESS(status)) {
    FltUnregisterFilter(Globals.Filter);
    return status;
  }
  status = FltStartFiltering(Globals.Filter);
  if (!NT_SUCCESS(status)) {
    FltCloseCommunicationPort(Globals.ServerPort);
    FltUnregisterFilter(Globals.Filter);
  }
  return status;
}
