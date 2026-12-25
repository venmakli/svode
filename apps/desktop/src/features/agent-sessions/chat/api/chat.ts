import {
  openAgentSession,
  type AgentSessionOpenIntentDto,
  type AgentSessionOpeningDto,
  type AgentSettingValueDto,
} from "@/platform/agent-runtime/agent-runtime-api";

export {
  agentRuntimeErrorCode,
  agentSettingRefusal,
  answerAgentInteraction,
  cancelAgentTurn,
  cancelAgentChild,
  forkAgentSession,
  holdDraftAgent,
  lastAgentDeclarations,
  promptAgentSession,
  readAgentActivityDetail,
  releaseAgentSession,
  releaseDraftAgent,
  setAgentSessionSetting,
  startAgentSession,
} from "@/platform/agent-runtime/agent-runtime-api";
export type {
  AgentActivityItemDto,
  AgentAssignmentDto,
  AgentCheckDto,
  AgentDeclarationDto,
  AgentDetailBlockDto,
  AgentDetailOutcomeDto,
  AgentExternalLivenessDto,
  AgentForkOutcomeDto,
  AgentInteractionAnswerDto,
  AgentLaunchUnavailableDto,
  AgentMediaSegmentDto,
  AgentPendingInteractionDto,
  AgentQuestionFieldDto,
  AgentRuntimeErrorCode,
  AgentTurnMarkDto,
  AgentSessionCommandDto,
  AgentSessionKeyDto,
  AgentSessionOpeningDto,
  AgentSessionSnapshotDto,
  AgentSessionStatusDto,
  AgentSessionUsageDto,
  AgentSessionValuesDto,
  AgentSettingRefusalDto,
  AgentSettingValueDto,
  AgentToolKindDto,
  StartedAgentSessionDto,
} from "@/platform/agent-runtime/agent-runtime-api";
export {
  getDefaultAgent,
  listChatAgents,
  setDefaultAgent,
} from "@/platform/agent-setup/agent-setup-api";
export type { DefaultAgentDto } from "@/platform/agent-setup/agent-setup-api";
export { signInAgent } from "@/platform/agent-setup/agent-setup-api";

const openings = new Map<string, Promise<AgentSessionOpeningDto>>();

/**
 * Opens a listed session in the chat for `intent`; an attaching opening
 * applies `settings` first. A surface mounted twice for one session shares the
 * opening in flight, so the agent replays it once.
 */
export function openSessionInChat(
  projectPath: string,
  sessionId: string,
  intent: AgentSessionOpenIntentDto,
  settings: AgentSettingValueDto[] = [],
  lease?:string,
): Promise<AgentSessionOpeningDto> {
  const key = `${projectPath}\n${sessionId}\n${intent}\n${JSON.stringify(settings)}\n${lease??""}`;
  const inFlight = openings.get(key);
  if (inFlight) return inFlight;
  const opening = openAgentSession(
    projectPath,
    sessionId,
    intent,
    settings,lease,
  ).finally(() => openings.delete(key));
  openings.set(key, opening);
  return opening;
}
