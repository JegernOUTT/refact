import { useRef, useState, type FormEvent } from "react";

// Match refact-auth-core/src/username.rs for new accounts only.
function usernameError(value: string): string | undefined {
  const length = [...value].length;
  if (length < 2 || length > 32) {
    return "Username must be 2 to 32 characters long.";
  }
  if (!/^[A-Za-z0-9]/.test(value)) {
    return "Start your username with A–Z, a–z or 0–9.";
  }
  if (/[^A-Za-z0-9._-]/.test(value)) {
    return "Use only A–Z, a–z, 0–9, dots, dashes or underscores.";
  }
  if (/^(owner|parent|peer|agent|system|refact)$/i.test(value)) {
    return "This username is reserved. Choose a different one.";
  }
  if (/^[A-Za-z]+-\d{2,8}$/.test(value)) {
    return "This looks like a chat alias. Try replacing the dash with _.";
  }
}

export function useUsernameValidation() {
  const ref = useRef<HTMLInputElement>(null);
  const [error, setError] = useState<string>();

  function validate(event: FormEvent<HTMLFormElement>) {
    const message = usernameError(ref.current?.value ?? "");
    if (message) {
      event.preventDefault();
      setError(message);
      ref.current?.focus();
    }
  }

  return { ref, error, validate, clear: () => setError(undefined) };
}
