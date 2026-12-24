import * as m from "@/paraglide/messages.js";
import { shownEntries, type ManualExpansion } from "./expansion";
import type { TimelineEntry, TimelineTurn } from "./timeline";

export interface MessageDate {
  iso: string;
  label: string;
  full: string;
  separator: string | null;
}

export interface VisibleEntry {
  entry: TimelineEntry;
  date: MessageDate | null;
}

export function messageCalendar(today: Date, locale: string) {
  const yesterday = new Date(today);
  yesterday.setDate(today.getDate() - 1);
  const short = new Intl.DateTimeFormat(locale, { day: "numeric", month: "short" });
  const long = new Intl.DateTimeFormat(locale, { dateStyle: "long" });
  const time = new Intl.DateTimeFormat(locale, { timeStyle: "short" });

  function dayLabel(date: Date) {
    if (date.toDateString() === today.toDateString()) return m.sessions_chat_today();
    if (date.toDateString() === yesterday.toDateString()) return m.sessions_chat_yesterday();
    return date.getFullYear() === today.getFullYear() ? short.format(date) : long.format(date);
  }

  return (turns: TimelineTurn[], manual: ManualExpansion) => {
    // A summary can hide a day boundary. Only visible dated messages advance it.
    let previousDay: string | undefined;
    function visible(entry: TimelineEntry): VisibleEntry {
      const timestamp = entry.kind === "user" || entry.kind === "message"
        ? entry.item.messageTimestampMs
        : undefined;
      if (timestamp == null) return { entry, date: null };
      const date = new Date(timestamp);
      const day = date.toDateString();
      const label = dayLabel(date);
      const clock = time.format(date);
      const separator = day === previousDay ? null : label;
      previousDay = day;
      return {
        entry,
        date: {
          iso: date.toISOString(),
          label: `${label}, ${clock}`,
          full: `${long.format(date)}, ${clock}`,
          separator,
        },
      };
    }
    return turns.map((turn) => ({
      turn,
      entries: shownEntries(manual, turn).map(visible),
    }));
  };
}
