export {
  actOnSshInspection,
  listSavedMachines,
  type SshSavedTarget,
  type SshSavedMachine,
  type ProjectProvisionRequest,
  type ProvisionKey,
  type SshProjectSelection,
  type SshParticipantProfile,
  chooseStandaloneArchive,
  answerSshInspection,
  cancelSshInspection,
  startSshInspection,
  type SshHostInspectionDto,
  type SshInspectionAction,
  type SshInstallOffer,
  type SshUpdateWorkDto,
  type SshInspectionEventDto,
  type SshRuntimeRecordDto,
} from "@/platform/ssh/inspection-api";

export {
  readMachineStatus,
  disconnectMachine,
  forgetMachine,
  stopLocalMachine,
  type MachineReportDto,
  type MachineIntent,
  type MachineControlResult,
  type LifecycleStatusDto,
  type RuntimeMode,
  type RuntimeGuaranteesDto,
} from "@/platform/ssh/machines-api";
export type { SshActiveWorkDto } from "@/platform/ssh/inspection-api";
