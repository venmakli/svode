import { EmptyHome, useHomeBootstrap } from "@/features/home";
import { StartupTarget } from "../startup";
import { MainLayout } from "./main-layout";

/** Home: the start screen without projects, the Home shell with them. */
export function HomeScreen() {
  const { ready, hasProjects } = useHomeBootstrap();
  if (!ready) return null;
  return hasProjects ? (
    <MainLayout view="home" />
  ) : (
    <>
      <StartupTarget />
      <EmptyHome />
    </>
  );
}
