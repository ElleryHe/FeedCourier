import { useEffect, useState } from "react";

function readMediaQuery(query: string, defaultMatches: boolean): boolean {
  if (
    typeof window === "undefined" ||
    typeof window.matchMedia !== "function"
  ) {
    return defaultMatches;
  }
  return window.matchMedia(query).matches;
}

export function useMediaQuery(
  query: string,
  defaultMatches = false,
): boolean {
  const [matches, setMatches] = useState<boolean>(() =>
    readMediaQuery(query, defaultMatches),
  );

  useEffect(() => {
    if (
      typeof window === "undefined" ||
      typeof window.matchMedia !== "function"
    ) {
      setMatches(defaultMatches);
      return;
    }

    const mql = window.matchMedia(query);
    setMatches(mql.matches);

    const onChange = (event: MediaQueryListEvent) => {
      setMatches(event.matches);
    };

    if (typeof mql.addEventListener === "function") {
      mql.addEventListener("change", onChange);
      return () => {
        mql.removeEventListener("change", onChange);
      };
    }

    mql.addListener(onChange);
    return () => {
      mql.removeListener(onChange);
    };
  }, [query, defaultMatches]);

  return matches;
}
