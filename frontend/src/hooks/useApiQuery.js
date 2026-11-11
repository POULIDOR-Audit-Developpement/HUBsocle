// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

import { useQuery } from '@tanstack/react-query'
import { useConfig } from '../context/ConfigContext'
import { useAuth } from '../context/AuthContext'
import { formatApiError } from './apiError'

/**
 * Hook wrapper autour de useQuery pour les appels API.
 *
 * - Résout l'URL de base via ConfigContext
 * - Injecte le token Bearer si disponible
 * - Accepte un endpoint relatif (ex: '/api/items')
 *
 * @param {Object} options
 * @param {string[]} options.queryKey - Clé de cache TanStack Query (ex: ['items', filterCategory])
 * @param {string} options.endpoint - Endpoint relatif (ex: '/api/test-data')
 * @param {Object} [options.params] - Query params à ajouter à l'URL
 * @param {boolean} [options.auth=false] - Forcer l'envoi du token (sinon envoyé si disponible)
 * @param {Object} [options.queryOptions] - Options additionnelles passées à useQuery
 * @returns {import('@tanstack/react-query').UseQueryResult}
 */
export function useApiQuery({ queryKey, endpoint, params, auth = false, queryOptions: nestedQueryOptions = {}, ...flatQueryOptions }) {
  const config = useConfig()
  const { token, refreshAccessToken } = useAuth()
  // Même piège que useApiMutation : la forme imbriquée documentée
  // `queryOptions: { refetchInterval: ... }` tombait dans le rest-spread et
  // n'était JAMAIS appliquée à useQuery (le polling du chat ne tournait pas).
  // Merge : flat prioritaire sur imbriqué. Porté d'exemple-app 0.25.0.
  const options = { ...nestedQueryOptions, ...flatQueryOptions }

  return useQuery({
    queryKey,
    queryFn: async () => {
      let url = `${config.apiUrl}${endpoint}`

      if (params) {
        const searchParams = new URLSearchParams()
        Object.entries(params).forEach(([key, value]) => {
          if (value !== undefined && value !== null && value !== '') {
            searchParams.set(key, value)
          }
        })
        const qs = searchParams.toString()
        if (qs) url += `?${qs}`
      }

      const makeHeaders = (tk) => {
        const h = {}
        if (tk) h['Authorization'] = `Bearer ${tk}`
        return h
      }

      let response = await fetch(url, { headers: makeHeaders(token) })

      if (response.status === 401 && token) {
        const refreshed = await refreshAccessToken()
        if (refreshed) {
          const newToken = localStorage.getItem(config.storageKeys?.accessToken || 'hub_token')
          response = await fetch(url, { headers: makeHeaders(newToken) })
        }
      }

      if (!response.ok) {
        const body = await response.json().catch(() => ({}))
        throw new Error(formatApiError(body.detail, `Erreur ${response.status}`))
      }

      return response.json()
    },
    enabled: Boolean(config.apiUrl) && (!auth || Boolean(token)),
    ...options,
  })
}
