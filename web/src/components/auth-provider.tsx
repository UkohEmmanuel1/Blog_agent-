"use client";
import { createContext, useContext } from "react";
type AuthValue = { session: boolean; loading: boolean };
const AuthContext = createContext<AuthValue>({ session: true, loading: false });
export function AuthProvider({ children }: { children: React.ReactNode }) {
  return <AuthContext.Provider value={{ session: true, loading: false }}>{children}</AuthContext.Provider>;
}
export function useAuth() { return useContext(AuthContext); }
