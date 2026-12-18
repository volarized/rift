"use client";

import { animate, useReducedMotion } from "motion/react";
import { useLayoutEffect, useState } from "react";
import { colorText } from "./answer-colors";

export function TypingCode({ source }: { source: string }) {
  const [visible, setVisible] = useState(source);
  const prefersReducedMotion = useReducedMotion();

  useLayoutEffect(() => {
    setVisible(source);
    if (!source || prefersReducedMotion) return;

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
  }, [source, prefersReducedMotion]);

  return (
    <>
      <span className="sr-only select-none">{source}</span>
      <code aria-hidden="true" className="answer-text">
        {colorText(visible).map((token) => (
          <span key={token.start} className={token.color && `answer-${token.color}`}>
            {token.text}
          </span>
        ))}
      </code>
    </>
  );
}
