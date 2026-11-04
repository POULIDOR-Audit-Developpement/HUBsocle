// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

// Exports publics du socle frontend POULIDOR
export { AuthProvider, useAuth } from './context/AuthContext.jsx'
export { ConfigProvider, useConfig } from './context/ConfigContext.jsx'
export { queryClient } from './lib/queryClient.js'
export { useApiQuery } from './hooks/useApiQuery.js'
export { useApiMutation } from './hooks/useApiMutation.js'
export { formatApiError } from './hooks/apiError.js'
export { default as MessageBanner } from './components/MessageBanner.jsx'
export { default as MessageArchive } from './components/MessageArchive.jsx'
export { default as LoginPrompt } from './components/LoginPrompt.jsx'
export { default as ErrorBoundary } from './components/ErrorBoundary.jsx'
