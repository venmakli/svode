import { useEffect, useId, useRef } from "react";
import { LoaderCircle } from "lucide-react";
import * as m from "@/paraglide/messages.js";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Avatar, AvatarFallback } from "@/components/ui/avatar";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { humanAvatar } from "@/features/identity";
import type { SshParticipantProfile } from "../api/machine-api";
import type { MachineProfile } from "../hooks/use-machine-profile";
import {
  SettingsActions,
  SettingsGroup,
  SettingsItem,
  SettingsRow,
  SettingsRowSkeleton,
} from "./settings-layout";

function ProfileAvatar({ profile }: { profile: SshParticipantProfile }) {
  const avatar = humanAvatar(profile);
  return (
    <Avatar size="sm">
      <AvatarFallback style={avatar.style} className="text-xs font-medium">
        {avatar.initials}
      </AvatarFallback>
    </Avatar>
  );
}

export function RemoteAuthorSection({
  profile,
  machineName,
  onEdit,
  connectionPending,
  connectionError,
}: {
  profile: MachineProfile | null;
  connectionPending?: boolean;
  connectionError?: string;
  machineName: string;
  onEdit: (() => void) | undefined;
}) {
  const identity = profile?.canonical?.profile;
  return (
    <SettingsGroup
      title={m.settings_git_identity_title()}
      description={m.settings_profile_source({ machine: machineName })}
      aria-busy={connectionPending || profile?.pending}
    >
      {connectionPending || profile?.pending ? (
        <SettingsRowSkeleton />
      ) : !profile || profile.error || !identity ? (
        <SettingsRow
          label={
            profile?.canonical && !profile.canonical.profile && !profile.error
              ? m.settings_profile_unconfirmed()
              : m.settings_profile_unavailable()
          }
          error={profile?.error ?? connectionError}
        >
          {profile && (
            <Button
              variant="outline"
              size="sm"
              onClick={() => void profile.refresh()}
              disabled={profile.pending}
            >
              {m.app_retry()}
            </Button>
          )}
          {onEdit && (
            <Button variant="ghost" size="sm" onClick={onEdit}>
              {m.settings_profile_edit()}
            </Button>
          )}
        </SettingsRow>
      ) : (
        <SettingsItem
          media={<ProfileAvatar profile={identity} />}
          title={identity.name}
          description={identity.email}
          actions={
            <>
              <Button
                variant="ghost"
                size="sm"
                onClick={() => void profile.refresh()}
                disabled={profile.pending}
              >
                {m.settings_profile_check()}
              </Button>
              {onEdit && (
                <Button variant="outline" size="sm" onClick={onEdit}>
                  {m.settings_profile_edit()}
                </Button>
              )}
            </>
          }
        />
      )}
    </SettingsGroup>
  );
}

export function MachineProfileSection({
  profile,
  focused,
}: {
  profile: MachineProfile;
  focused?: boolean;
}) {
  const id = useId();
  const group = useRef<HTMLElement>(null);
  useEffect(() => {
    if (focused) {
      group.current?.scrollIntoView?.({ block: "nearest" });
      group.current?.focus();
    }
  }, [focused]);
  return (
    <SettingsGroup
      ref={group}
      tabIndex={focused ? -1 : undefined}
      title={m.settings_participant_profile()}
      description={m.settings_profile_history_note()}
      aria-busy={profile.pending || profile.saving}
      callout={
        profile.error ? (
          <Alert variant="destructive">
            <AlertTitle>{m.settings_profile_check_title()}</AlertTitle>
            <AlertDescription>{profile.error}</AlertDescription>
          </Alert>
        ) : profile.stale ? (
          <Alert>
            <AlertTitle>{m.settings_git_identity_stale_title()}</AlertTitle>
            <AlertDescription>
              <p>{m.settings_git_identity_stale_description()}</p>
              {profile.canonical?.profile && (
                <>
                  <p>
                    {profile.canonical.profile.name} &lt;
                    {profile.canonical.profile.email}&gt;
                  </p>
                  <div className="flex flex-wrap gap-2 pt-2">
                    <Button
                      variant="outline"
                      size="sm"
                      onClick={profile.useLatest}
                    >
                      {m.settings_git_identity_use_latest()}
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      onClick={profile.keepDraft}
                    >
                      {m.settings_git_identity_keep_draft()}
                    </Button>
                  </div>
                </>
              )}
            </AlertDescription>
          </Alert>
        ) : null
      }
    >
      {profile.draft ? (
        <>
          <SettingsRow
            label={m.identity_name_label()}
            htmlFor={`${id}-name`}
            error={!profile.nameValid ? m.identity_name_empty() : null}
          >
            <Input
              id={`${id}-name`}
              value={profile.draft.name}
              aria-invalid={!profile.nameValid}
              className="w-64 max-w-full"
              disabled={profile.saving}
              onChange={(event) => profile.edit("name", event.target.value)}
            />
          </SettingsRow>
          <SettingsRow
            label={m.identity_email_label()}
            htmlFor={`${id}-email`}
            error={!profile.emailValid ? m.identity_email_invalid() : null}
          >
            <Input
              id={`${id}-email`}
              type="email"
              value={profile.draft.email}
              aria-invalid={!profile.emailValid}
              className="w-64 max-w-full"
              disabled={profile.saving}
              onChange={(event) => profile.edit("email", event.target.value)}
            />
          </SettingsRow>
          <SettingsActions>
            <Button
              variant="outline"
              type="button"
              disabled={profile.saving || profile.pending}
              onClick={() => void profile.refresh()}
            >
              {m.settings_profile_check()}
            </Button>
            <Button
              type="button"
              disabled={!profile.canSave}
              onClick={() => void profile.save()}
            >
              {profile.saving && (
                <LoaderCircle
                  data-icon="inline-start"
                  className="animate-spin"
                />
              )}
              {m.identity_save()}
            </Button>
          </SettingsActions>
        </>
      ) : profile.pending ? (
        <SettingsRowSkeleton />
      ) : (
        <SettingsRow
          label={
            profile.canonical
              ? m.settings_profile_unconfirmed()
              : m.settings_profile_unavailable()
          }
        >
          <Button
            variant="outline"
            size="sm"
            onClick={() => void profile.refresh()}
          >
            {m.app_retry()}
          </Button>
        </SettingsRow>
      )}
    </SettingsGroup>
  );
}
