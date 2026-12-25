import { useLayoutEffect, useRef, useState } from "react";
import { Button } from "@/components/ui/button";
import {
  Tooltip,
  TooltipContent,
  TooltipTrigger,
} from "@/components/ui/tooltip";
import {
  DropdownMenu,
  DropdownMenuTrigger,
  DropdownMenuGroup,
  DropdownMenuContent,
  DropdownMenuItem,
} from "@/components/ui/dropdown-menu";
import type { AgentAssignmentDto as Assignment } from "../api/chat";
import {
  useChildNavigation,
  useChildBadges,
  useDuration,
} from "../hooks/use-delegation";
import { childName, childStatus } from "../model/delegation";
import { ChildIndicator } from "./child-group";
import * as m from "@/paraglide/messages.js";

function Details({ row }: { row: Assignment }) {
  const duration = useDuration([row]);
  return (
    <span className="flex min-w-0 flex-col gap-1 wrap-anywhere">
      <span>
        {childName(row)} · {childStatus(row)}
      </span>
      {row.description && row.description !== childName(row) && (
        <span>{row.description}</span>
      )}
      {row.lastAction && <span>{row.lastAction}</span>}
      <span>
        {[duration, m.sessions_child_actions({ count: row.actions })]
          .filter(Boolean)
          .join(" · ")}
      </span>
    </span>
  );
}

export function ChildBadges() {
  const navigation = useChildNavigation();
  const badges = useChildBadges(
    navigation?.rows ?? [],
    navigation?.seen ?? new Set(),
  );
  const container = useRef<HTMLDivElement>(null);
  const overflow = useRef<HTMLButtonElement>(null);
  const focused = useRef<Element | null>(null);
  const [width, setWidth] = useState(0);
  const visible = badges.length > 0;
  useLayoutEffect(() => {
    const node = container.current;
    if (!node) return;
    const observer = new ResizeObserver(([entry]) =>
      setWidth(entry.contentRect.width),
    );
    observer.observe(node);
    return () => observer.disconnect();
  }, [visible]);
  useLayoutEffect(() => {
    const previous = focused.current;
    if (
      previous &&
      !previous.isConnected &&
      document.activeElement === document.body
    ) {
      const next =
        overflow.current ?? container.current?.querySelector("button");
      if (next) next.focus();
      else navigation?.restore();
    }
    if (previous && !previous.isConnected) focused.current = null;
  });
  const capacity = Math.max(1, Math.floor((width - 48) / 160));
  if (!navigation || !visible) return null;
  const more = badges.slice(capacity);
  return (
    <div
      data-child-badges
      ref={container}
      className="flex min-w-0 shrink-0 gap-1"
      onFocus={(event) => {
        focused.current = event.target;
      }}
      onBlur={(event) => {
        if (event.relatedTarget) focused.current = null;
      }}
    >
      {badges.slice(0, capacity).map((row) => (
        <Tooltip key={row.id}>
          <TooltipTrigger asChild>
            <Button
              size="xs"
              variant="outline"
              className="min-w-0 max-w-56 shrink"
              aria-label={childName(row) + " · " + childStatus(row)}
              onClick={(event) => navigation.open(row, event.currentTarget)}
            >
              <ChildIndicator row={row} />
              <span className="min-w-0 truncate">{childName(row)}</span>
              <span className="max-w-1/2 truncate text-muted-foreground">
                {childStatus(row)}
              </span>
            </Button>
          </TooltipTrigger>
          <TooltipContent className="max-w-72">
            <Details row={row} />
          </TooltipContent>
        </Tooltip>
      ))}
      {more.length > 0 && (
        <DropdownMenu>
          <DropdownMenuTrigger asChild>
            <Button
              ref={overflow}
              size="xs"
              variant="ghost"
              aria-label={m.sessions_child_more({ count: more.length })}
            >
              +{more.length}
            </Button>
          </DropdownMenuTrigger>
          <DropdownMenuContent align="end" className="max-w-72">
            <DropdownMenuGroup>
              {more.map((row) => (
                <DropdownMenuItem
                  key={row.id}
                  onSelect={() => navigation.open(row, overflow.current)}
                >
                  <ChildIndicator row={row} />
                  <Details row={row} />
                </DropdownMenuItem>
              ))}
            </DropdownMenuGroup>
          </DropdownMenuContent>
        </DropdownMenu>
      )}
    </div>
  );
}
