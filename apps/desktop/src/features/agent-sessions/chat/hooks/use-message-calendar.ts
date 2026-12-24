import { useEffect, useMemo, useState } from "react";
import { getLocale } from "@/paraglide/runtime.js";
import { messageCalendar } from "../model/message-dates";

export function useMessageCalendar() {
  const [today, setToday] = useState(() => new Date());
  const locale = getLocale();
  useEffect(() => {
    const midnight = new Date(today);
    midnight.setHours(24, 0, 0, 0);
    const refresh = () => setToday(new Date());
    const timer = window.setTimeout(refresh, midnight.getTime() - Date.now());
    window.addEventListener("focus", refresh);
    document.addEventListener("visibilitychange", refresh);
    return () => {
      window.clearTimeout(timer);
      window.removeEventListener("focus", refresh);
      document.removeEventListener("visibilitychange", refresh);
    };
  }, [today]);
  return useMemo(() => messageCalendar(today, locale), [today, locale]);
}
