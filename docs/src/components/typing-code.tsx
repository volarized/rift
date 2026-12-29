"use client";

import { animate, useReducedMotion } from "motion/react";
import { createContext, useContext, useLayoutEffect, useState } from "react";
import { colorLines } from "./answer-colors";

/** True once the reader has switched a tab or format: answers shown at page load do not type. */
export const TypingAnimation = createContext(false);

export function TypingCode({ source }: { source: string }) {
  const [visible, setVisible] = useState(source);
  const typeOnMount = useContext(TypingAnimation);
  const [typing] = useState(typeOnMount);
  const prefersReducedMotion = useReducedMotion();

  useLayoutEffect(() => {
    setVisible(source);
    if (!typing || !source || prefersReducedMotion) return;

    const characters = Array.from(source);
    setVisible("");
    const animation = animate(0, characters.length, {
      duration: 0.5,
      ease: [0.22, 1, 0.36, 1],
      onUpdate: (count) => {
        setVisible(characters.slice(0, Math.floor(count)).join(""));
      },
      onComplete: () => {
        setVisible(source);
      },
    });
    return () => {
      animation.stop();
    };
  }, [typing, source, prefersReducedMotion]);

  return (
    <>
      <span className="sr-only select-none">{source}</span>
      <code aria-hidden="true" className="answer-text">
        {/* Fumadocs lays out each child of `code` as one row, so a child is one line. */}
        {colorLines(visible).map((line) => (
          <span key={line[0].start}>
            {line.map((token) => (
              <span key={token.start} className={token.color && `answer-${token.color}`}>
                {token.text}
              </span>
            ))}
          </span>
        ))}
      </code>
    </>
  );
}
