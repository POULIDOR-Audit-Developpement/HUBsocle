// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

import React, { createContext, useContext, useState, useEffect, useCallback, useRef, useMemo } from 'react'
import { useConfig } from './ConfigContext'
import config from '../config'

const AuthContext = createContext(null)

// Helper: En HTTPS, utiliser le proxy /hub/ pour éviter Mixed Content
function getHubApiUrl(configHubApiUrl) {
  if (window.location.protocol === 'https:') {
    return `${window.location.origin}/hub`
  }
  return configHubApiUrl
}

// Décoder le token JWT (sans validation - la validation se fait côté serveur)
function decodeToken(token) {
  if (!token) return null
  
  try {
    const parts = token.split('.')
    if (parts.length !== 3) return null
    
    const payload = parts[1]
    const decoded = atob(payload.replace(/-/g, '+').replace(/_/g, '/'))
    return JSON.parse(decoded)
  } catch (error) {
    console.error('Erreur décodage token:', error)
    return null
  }
}

// Extraire le token de l'URL et du localStorage à l'initialisation (synchrone)
function getInitialToken() {
  const urlParams = new URLSearchParams(window.location.search)
  const urlToken = urlParams.get('token') || urlParams.get('access_token')
  const urlRefreshToken = urlParams.get('refresh_token')
  const error = urlParams.get('error')

  if (urlToken) {
    console.log('✅ Token reçu du Hub')
    localStorage.setItem(config.storageKeys.accessToken, urlToken)
    if (urlRefreshToken) {
      localStorage.setItem(config.storageKeys.refreshToken, urlRefreshToken)
    } else {
      // Token de lancement SANS refresh token associé (flux de lancement HUB).
      // Le refresh token localStorage provient alors d'une session précédente :
      // il a été consommé par la rotation du HUB (rotation à chaque refresh) et
      // est donc révoqué. Le conserver provoquerait un 401 au prochain refresh
      // → logout() → fermeture immédiate de l'onglet au lancement suivant
      // (bug « onglet qui se referme, il faut recliquer »).
      console.log('🧹 Refresh token localStorage périmé (lancement sans refresh_token) — purge')
      localStorage.removeItem(config.storageKeys.refreshToken)
    }
    // Nettoyer l'URL (sans reload)
    window.history.replaceState({}, document.title, window.location.pathname)
    return urlToken
  }

  if (error) {
    console.error('❌ Erreur d\'authentification:', error)
    window.history.replaceState({}, document.title, window.location.pathname)
  }

  return localStorage.getItem(config.storageKeys.accessToken)
}

// Verrou inter-onglets : un seul onglet de l'app peut rotationner le refresh
// token à la fois (localStorage partagé). ATTENTION : navigator.locks n'existe
// qu'en secure context (HTTPS ou localhost) — sur un accès LAN en HTTP pur,
// le fallback sans lock s'applique et c'est la grâce serveur (60 s) qui
// neutralise la course. Sans navigator.locks (vieux navigateurs), fallback =
// exécution directe (comportement historique).
const TOKEN_REFRESH_LOCK = 'hub-token-refresh'

// Décoder et valider le token (synchrone)
function getInitialUser(token) {
  if (!token) return null
  const decoded = decodeToken(token)
  if (decoded && decoded.exp) {
    const now = Math.floor(Date.now() / 1000)
    if (decoded.exp > now) return decoded
  }
  return null
}

export function AuthProvider({ children }) {
  const appConfig = useConfig()
  const [token, setToken] = useState(getInitialToken)
  const [user, setUser] = useState(() => getInitialUser(token))
  const [unreadMessages, setUnreadMessages] = useState([])
  const [unreadCount, setUnreadCount] = useState(0)
  const [activeMessages, setActiveMessages] = useState([])

  // État du boot constaté SYNCHRONEMENT (aucun re-calcul au re-render) :
  // une session app invalide + refresh token stocké → tentative de
  // restauration silencieuse ; sans aucun token → vérification SSO auto.
  // Ces états évitent le flash de l'écran « Se connecter » avant décision.
  const [boot] = useState(() => ({
    hasRefreshToken: Boolean(localStorage.getItem(config.storageKeys.refreshToken)),
    hadErrorParam: new URLSearchParams(window.location.search).has('error'),
  }))
  const [restoring, setRestoring] = useState(() => !user && boot.hasRefreshToken)
  const [ssoChecking, setSsoChecking] = useState(() => !user && !boot.hasRefreshToken)

  // URL du Hub avec support du proxy HTTPS
  const hubApiUrl = useMemo(() => 
    getHubApiUrl(appConfig.hubApiUrl), 
    [appConfig.hubApiUrl]
  )

  // (le useEffect « Décoder et vérifier le token » est posé PLUS BAS, après
  // les définitions de logout/renewFromHub qu'il référence dans ses deps —
  // placé avant, il déclenchait un TDZ « Cannot access 'x' before
  // initialization » au premier render, cf. app pilote 05a2aff.)

  // Sync inter-onglets : quand un autre onglet de la même app met à jour le
  // token dans localStorage (rotation sous verrou), adopter la nouvelle
  // valeur. Sans ça, un onglet garde un JWT expiré « en mémoire » et retente
  // un refresh avec un refresh token déjà consommé.
  useEffect(() => {
    const onStorage = (event) => {
      if (event.key === config.storageKeys.accessToken && event.newValue && event.newValue !== token) {
        console.log('🔁 Token mis à jour par un autre onglet — synchronisation')
        setToken(event.newValue)
      }
    }
    window.addEventListener('storage', onStorage)
    return () => window.removeEventListener('storage', onStorage)
  }, [token])

  const login = useCallback(() => {
    const callbackUrl = encodeURIComponent(window.location.origin + window.location.pathname)
    const hubLoginUrl = `${appConfig.hubFrontendUrl}?callback=${callbackUrl}`
    console.log('🔐 Redirection vers le Hub:', hubLoginUrl)
    window.location.href = hubLoginUrl
  }, [appConfig.hubFrontendUrl])

  // Purge locale des tokens SANS redirection (échec de restauration silencieuse).
  const purgeLocalTokens = useCallback(() => {
    localStorage.removeItem(config.storageKeys.accessToken)
    localStorage.removeItem(config.storageKeys.refreshToken)
    setToken(null)
    setUser(null)
  }, [])

  const logout = useCallback(() => {
    purgeLocalTokens()

    // Rediriger vers le Hub pour déconnexion complète
    const callbackUrl = encodeURIComponent(window.location.origin + window.location.pathname)
    const hubLogoutUrl = `${appConfig.hubFrontendUrl}?action=logout&callback=${callbackUrl}`
    console.log('🚪 Déconnexion via le Hub')
    window.location.href = hubLogoutUrl
  }, [appConfig.hubFrontendUrl, purgeLocalTokens])

  // Renouvelle le token via le « lancement » HUB (comme un clic sur l'icône
  // de l'app dans le catalogue) : le Hub délivre un access token frais ET un
  // refresh token dédié — re-délivrance SILENCIEUSE à l'expiration, utile
  // aux longs traitements (ex. captures de centaines de pages), sans tuer la
  // session OIDC du Hub (~8 h). Porté de l'app Contrôle-TG (prod 04/12/2026 :
  // jeton de 30 min, lancement sans refresh — logout() tuait la session Hub
  // « pour de bon » et fermait la fenêtre en plein travail).
  const renewFromHub = useCallback(async () => {
    try {
      const jeton = token || localStorage.getItem(config.storageKeys.accessToken)
      if (!jeton) return false
      const response = await fetch(
        `${hubApiUrl}/api/auth/apps/${config.appSlug}/launch`,
        { method: 'POST', headers: { Authorization: `Bearer ${jeton}` } }
      )
      if (!response.ok) return false
      const data = await response.json()
      if (!data.access_token) return false
      localStorage.setItem(config.storageKeys.accessToken, data.access_token)
      if (data.refresh_token) {
        localStorage.setItem(config.storageKeys.refreshToken, data.refresh_token)
      }
      setToken(data.access_token)
      console.log('✅ Token renouvelé via le lancement HUB')
      return true
    } catch (exc) {
      console.warn('Renouvellement HUB impossible :', exc)
      return false
    }
  }, [token, hubApiUrl])

  // Décoder et vérifier le token quand il change (après refresh par ex.).
  // Placé APRÈS les définitions de logout/renewFromHub : référencés dans le
  // tableau de deps, ils déclenchaient un TDZ « Cannot access 'x' before
  // initialization » au premier render (régression 05a2aff côté app pilote).
  // À l'EXPIRATION : re-délivrance SILENCIEUSE (renewFromHub), logout() en
  // dernier recours (redirection Hub en déconnexion complète).
  useEffect(() => {
    if (!token) return
    const decoded = decodeToken(token)
    if (decoded && decoded.exp) {
      const now = Math.floor(Date.now() / 1000)
      if (decoded.exp > now) {
        setUser(decoded)
      } else {
        renewFromHub().then((ok) => {
          if (!ok) logout()
        })
      }
    }
  }, [token, renewFromHub, logout])

  // Référence pour éviter le rafraîchissement en double
  const refreshingRef = useRef(false)

  const refreshAccessToken = useCallback(async (quiet = false) => {
    const readStoredRefresh = () => localStorage.getItem(config.storageKeys.refreshToken)
    const initialRefresh = readStoredRefresh()
    if (!initialRefresh) {
      console.error('Pas de refresh token disponible')
      return false
    }

    const runLocked = (fn) =>
      navigator.locks?.request
        ? navigator.locks.request(TOKEN_REFRESH_LOCK, fn)
        : fn()

    try {
      return await runLocked(async () => {
        if (refreshingRef.current) {
          console.log('⏳ Rafraîchissement déjà en cours...')
          return false
        }

        // Sous le lock : un autre onglet a-t-il déjà rotationné pendant
        // notre attente ? (le refresh token stocké a changé)
        const storedNow = readStoredRefresh()
        const storedAccess = localStorage.getItem(config.storageKeys.accessToken)
        if (storedNow && storedNow !== initialRefresh && storedAccess) {
          console.log('🔁 Refresh déjà effectué par un autre onglet — adoption du token')
          setToken(storedAccess)
          return true
        }

        refreshingRef.current = true
        try {
          const response = await fetch(`${hubApiUrl}/api/auth/token/refresh`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ refresh_token: storedNow || initialRefresh })
          })

          if (response.ok) {
            const data = await response.json()
            localStorage.setItem(config.storageKeys.accessToken, data.access_token)
            setToken(data.access_token)

            if (data.refresh_token) {
              localStorage.setItem(config.storageKeys.refreshToken, data.refresh_token)
            }

            console.log('✅ Token rafraîchi')
            return true
          }

          // 401 : un autre onglet a peut-être réussi entre-temps → re-lecture
          const retryRefresh = readStoredRefresh()
          const retryAccess = localStorage.getItem(config.storageKeys.accessToken)
          if (retryRefresh && retryRefresh !== (storedNow || initialRefresh) && retryAccess) {
            console.log('🔁 401 mais un autre onglet a refresh — adoption du token')
            setToken(retryAccess)
            return true
          }

          console.error('❌ Échec rafraichissement token')
          if (quiet) {
            // Restauration silencieuse au boot : purge locale sans redirection —
            // l'utilisateur reste sur l'app (l'auto-SSO prendra le relais si la
            // session Hub est encore valide).
            purgeLocalTokens()
          } else {
            logout()
          }
          return false
        } finally {
          refreshingRef.current = false
        }
      })
    } catch (error) {
      console.error('❌ Erreur rafraîchissement token:', error)
      return false
    }
  }, [hubApiUrl, logout, purgeLocalTokens])

  // Refresh proactif du token AVANT expiration (place APRES refreshAccessToken)
  useEffect(() => {
    if (!token) return

    const decoded = decodeToken(token)
    if (!decoded?.exp) return

    const now = Math.floor(Date.now() / 1000)
    const expiresIn = decoded.exp - now
    if (expiresIn <= 0) return

    const refreshBefore = Math.max(expiresIn - 120, 10) * 1000
    console.log(`⏰ Refresh token programmé dans ${Math.round(refreshBefore / 1000)}s (exp dans ${expiresIn}s)`)

    let catchupTimer = null
    const timer = setTimeout(() => {
      console.log('🔄 Refresh proactif du token...')
      refreshAccessToken().then((ok) => {
        if (!ok && localStorage.getItem(config.storageKeys.accessToken)) {
          // Rattrapage 30 s : un échec transitoire (Hub en redémarrage…) ne
          // doit pas laisser le token expirer sans retry — c'est ce silence
          // qui a nourri le storm 401 SSE du 29/11/2026 (714 échecs/h pendant
          // 3 h). En échec définitif (refresh token révoqué), le refresh a
          // déjà purgé le token : le garde ci-dessus stoppe la boucle.
          console.warn('⚠️ Refresh proactif échoué — rattrapage dans 30s')
          catchupTimer = setTimeout(() => refreshAccessToken(), 30000)
        }
      })
    }, refreshBefore)

    return () => {
      clearTimeout(timer)
      if (catchupTimer) clearTimeout(catchupTimer)
    }
  }, [token, refreshAccessToken])

  // ===== Restauration de session au boot =====
  // 1. Refresh token stocké + access token invalide → refresh silencieux
  //    (l'app reçoit un refresh_token au lancement depuis le Hub).
  // 2. Aucun token local → la session Hub vit dans le localStorage du Hub
  //    (invisible depuis l'app) : passage par le Hub SSO, qui renvoie
  //    immédiatement un token si une session dashboard existe. Sans session,
  //    le Hub affiche son écran de connexion (comportement SSO standard).
  // Garde-fous anti-boucle : une seule tentative par onglet (sessionStorage),
  // jamais si le retour précédent portait ?error=, et jamais si le Hub est
  // injoignable (health/detailed de l'app : endpoint public qui sonde le Hub).
  const SSO_AUTO_FLAG = 'hub_sso_auto_done'
  const bootDoneRef = useRef(false)

  useEffect(() => {
    if (bootDoneRef.current || !appConfig.loaded) return
    if (user) {
      bootDoneRef.current = true
      setRestoring(false)
      setSsoChecking(false)
      return
    }
    bootDoneRef.current = true

    const autoSso = async () => {
      if (boot.hadErrorParam || sessionStorage.getItem(SSO_AUTO_FLAG)) {
        console.log('🔒 Auto-SSO déjà tenté (ou retour en erreur) — écran de connexion')
        setSsoChecking(false)
        return
      }
      try {
        const res = await fetch(`${appConfig.apiUrl}/api/health/detailed`, {
          method: 'GET',
          signal: AbortSignal.timeout(4000),
        })
        if (!res.ok) throw new Error(`HTTP ${res.status}`)
        const data = await res.json()
        const hubReachable = Boolean(data?.hub?.can_authenticate || data?.hub?.connected)
        if (!hubReachable) {
          console.log('🔒 Hub injoignable — pas de redirection SSO automatique')
          setSsoChecking(false)
          return
        }
      } catch (error) {
        console.warn('🔒 Health check indisponible — pas de redirection SSO automatique:', error)
        setSsoChecking(false)
        return
      }
      console.log('🔐 Session Hub probable — redirection SSO automatique...')
      sessionStorage.setItem(SSO_AUTO_FLAG, String(Date.now()))
      setSsoChecking(true)
      login()
    }

    const restoreOrCheck = async () => {
      if (boot.hasRefreshToken) {
        console.log('🔁 Restauration silencieuse de la session (refresh token stocké)...')
        const restored = await refreshAccessToken(true)
        if (restored) {
          setRestoring(false)
          return
        }
        // Refresh token mort : purge silencieuse déjà faite — la session
        // Hub (dashboard) peut néanmoins rester valide → tentative auto-SSO.
      }
      await autoSso()
      setRestoring(false)
    }

    restoreOrCheck()
  }, [appConfig.loaded, appConfig.apiUrl, user, boot, refreshAccessToken, login])

  // Session établie : lever le garde anti-boucle SSO de cet onglet.
  useEffect(() => {
    if (user) sessionStorage.removeItem(SSO_AUTO_FLAG)
  }, [user])

  // Écouter les événements SSE du Hub pour les changements de permissions
  useEffect(() => {
    if (!user || !hubApiUrl) return
    
    let eventSource = null
    let reconnectTimeout = null
    // Garde anti-fuite : une reprise recovery asynchrone (refresh en cours
    // pendant un logout / refresh par un autre chemin) ne doit jamais
    // replanifier une connexion après le démontage de l'effet.
    let recoveryAborted = false

    // Identité numérique du user courant pour les payloads SSE ciblés.
    // La refonte du flux SSE (HUB_base 3.122.0) identifie le destinataire par
    // user_id : plus d'username dans les payloads (assainissement, ciblage
    // serveur). On fetch /api/auth/me une fois pour connaître cet id ; en cas
    // d'échec, on réagit quand même aux événements ciblés — le ciblage
    // serveur garantit déjà que l'événement concerne l'utilisateur connecté.
    let myUserId = null
    fetch(`${hubApiUrl}/api/auth/me`, {
      headers: { Authorization: `Bearer ${token}` },
    })
      .then(res => (res.ok ? res.json() : null))
      .then(me => {
        if (me?.id != null) myUserId = me.id
      })
      .catch(() => {})

    // Garde d'appartenance : l'événement est pour l'utilisateur courant si le
    // user_id du payload correspond au sien ; si l'id local est inconnu
    // (fetch /me échoué), le ciblage serveur est la seule source de vérité.
    const isForCurrentUser = (payload) =>
      myUserId == null ||
      (payload?.user_id != null && String(payload.user_id) === String(myUserId))
    
    const connectSSE = () => {
      try {
        // EventSource ne supporte pas les headers custom (Authorization).
        // On passe le token JWT en query param (?token=) pour l'auth.
        const sseUrl = `${hubApiUrl}/api/events/stream?token=${encodeURIComponent(token)}&app=${encodeURIComponent(config.appSlug)}`
        console.log('🔌 Connexion SSE au Hub:', sseUrl.replace(token, '***'))
        eventSource = new EventSource(sseUrl)
        
        eventSource.onopen = () => {
          console.log('✅ SSE connecté - écoute des changements de permissions')
        }
        
        eventSource.onmessage = async (event) => {
          try {
            const data = JSON.parse(event.data)
            
            // Ignorer les ping keep-alive
            if (data.type === 'ping' || data.type === 'connected') return
            
            console.log('📡 SSE event:', data.type, data.data)
            
            // Changement de permissions de l'utilisateur courant
            if (data.type === 'user_permissions_changed') {
              if (isForCurrentUser(data.data)) {
                console.log('🔄 Vos permissions ont changé, rafraîchissement du token...')
                const refreshed = await refreshAccessToken()
                if (refreshed) {
                  console.log('✅ Permissions mises à jour')
                }
              }
            }
            
            // Déconnexion forcée par l'admin
            if (data.type === 'force_logout') {
              if (isForCurrentUser(data.data)) {
                console.log('Déconnexion forcée par l\'administrateur')
                // Notification via MessageBanner (pas d'alert() bloquant),
                // puis déconnexion après un court délai pour laisser le message lu.
                setActiveMessages(prev => [{
                  id: `local-force-logout-${Date.now()}`,
                  title: 'Session révoquée',
                  body: 'Votre session a été révoquée par un administrateur. Vous allez être déconnecté.',
                  priority: 'urgent',
                  created_at: new Date().toISOString(),
                }, ...prev])
                setTimeout(() => logout(), 2000)
              }
            }
            
            // Message utilisateur reçu via SSE
            if (data.type === 'user_message') {
              console.log('📩 Nouveau message:', data.data?.title)
              setUnreadMessages(prev => [data.data, ...prev])
              setUnreadCount(prev => prev + 1)
              setActiveMessages(prev => [data.data, ...prev])
            }
            
          } catch (e) {
            console.warn('SSE: erreur parsing message', e)
          }
        }
        
        // Recovery-aware (storm 401 du 29/11/2026) : ne JAMAIS replanifier
        // connectSSE avec le token figé dans la closure. Chaque reprise
        // re-lecte le token STOCKÉ et le rafraîchit s'il est expiré.
        const recover = async () => {
          if (recoveryAborted) return

          // 1. Re-lecture du token stocké (rotation possible par un autre
          //    onglet pendant la coupure).
          const storedToken = localStorage.getItem(config.storageKeys.accessToken)
          if (!storedToken) {
            // Token absent : session perdue — re-login via le Hub (les
            // garde-fous anti-boucle SSO limitent la tentative à une fois
            // par onglet).
            console.warn('⚠️ SSE: token absent — re-login')
            login()
            return
          }

          const decoded = decodeToken(storedToken)
          const now = Math.floor(Date.now() / 1000)
          if (decoded?.exp && decoded.exp > now) {
            if (storedToken === token) {
              // Token courant encore valide → simple reconnexion planifiée.
              reconnectTimeout = setTimeout(connectSSE, 10000)
            } else {
              // Adopter le token stocké (rotation par un autre onglet) :
              // le setToken redéclenche l'effet et la connexion SSE.
              setToken(storedToken)
            }
            return
          }

          // 2. Token expiré → refresh AVANT reconnexion. En cas de succès, le
          //    setToken déclenche la reconnexion via les deps de l'effet.
          console.warn('⚠️ SSE: token expiré — refresh avant reconnexion')
          const refreshed = await refreshAccessToken()
          if (refreshed || recoveryAborted) return

          // 3. Refresh impossible : purge locale déjà faite (session morte,
          //    effet démonté via `user`) — sinon Hub toujours injoignable :
          //    nouvelle tentative recovery dans 30 s au lieu du storm 401.
          if (localStorage.getItem(config.storageKeys.accessToken)) {
            console.warn('⚠️ SSE: Hub injoignable — recovery dans 30s')
            reconnectTimeout = setTimeout(recover, 30000)
          }
        }

        eventSource.onerror = () => {
          console.warn('⚠️ SSE déconnecté, recovery dans 10s...')
          eventSource?.close()
          reconnectTimeout = setTimeout(recover, 10000)
        }
        
      } catch (e) {
        console.warn('SSE: impossible de créer la connexion', e)
      }
    }
    
    connectSSE()
    
    return () => {
      recoveryAborted = true
      if (reconnectTimeout) clearTimeout(reconnectTimeout)
      if (eventSource) {
        eventSource.close()
        console.log('🔌 SSE déconnecté')
      }
    }
  }, [user, token, hubApiUrl, refreshAccessToken, logout, login])

  // Charger les messages non-lus depuis le Hub au login
  useEffect(() => {
    if (!user || !hubApiUrl || !token) return

    const loadMessages = async () => {
      try {
        // Charger le compteur non-lus
        const countRes = await fetch(`${hubApiUrl}/api/messages/me/unread-count`, {
          headers: { 'Authorization': `Bearer ${token}` }
        })
        if (countRes.ok) {
          const countData = await countRes.json()
          setUnreadCount(countData.count || 0)
        }

        // Charger les messages
        const msgRes = await fetch(`${hubApiUrl}/api/messages/me`, {
          headers: { 'Authorization': `Bearer ${token}` }
        })
        if (msgRes.ok) {
          const msgData = await msgRes.json()
          // Le Hub renvoie GET /api/messages/me paginé : {messages, total,
          // page, page_size} (compat historique : liste brute acceptée).
          const items = Array.isArray(msgData)
            ? msgData
            : (Array.isArray(msgData?.messages) ? msgData.messages : [])
          setUnreadMessages(items)
          // Peupler le bandeau avec les messages non-lus
          setActiveMessages(items.filter(m => !m.is_read))
        }
      } catch (e) {
        console.warn('Messages: impossible de charger les messages', e)
      }
    }

    loadMessages()
  }, [user, hubApiUrl, token])

  // Marquer un message comme lu
  const markMessageRead = useCallback(async (messageId) => {
    try {
      const res = await fetch(`${hubApiUrl}/api/messages/${messageId}/read`, {
        method: 'POST',
        headers: { 'Authorization': `Bearer ${token}` }
      })
      if (res.ok) {
        setUnreadMessages(prev => prev.map(m =>
          m.id === messageId ? { ...m, is_read: true } : m
        ))
        setUnreadCount(prev => Math.max(0, prev - 1))
      }
    } catch (e) {
      console.warn('Messages: erreur marquage lu', e)
    }
  }, [hubApiUrl, token])

  // Marquer tous les messages comme lus
  const markAllMessagesRead = useCallback(async () => {
    try {
      const res = await fetch(`${hubApiUrl}/api/messages/read-all`, {
        method: 'POST',
        headers: { 'Authorization': `Bearer ${token}` }
      })
      if (res.ok) {
        setUnreadMessages(prev => prev.map(m => ({ ...m, is_read: true })))
        setUnreadCount(0)
      }
    } catch (e) {
      console.warn('Messages: erreur marquage tous lus', e)
    }
  }, [hubApiUrl, token])

  // Fermer un message du bandeau (le retire du bandeau + marque lu)
  const dismissMessage = useCallback(async (messageId) => {
    setActiveMessages(prev => prev.filter(m => m.id !== messageId))
    await markMessageRead(messageId)
  }, [markMessageRead])

  // Fermer tous les messages du bandeau
  const dismissAllMessages = useCallback(async () => {
    setActiveMessages([])
    await markAllMessagesRead()
  }, [markAllMessagesRead])

  // Fetch authentifié avec gestion automatique du refresh
  const authFetch = useCallback(async (url, options = {}) => {
    const fullUrl = url.startsWith('http') ? url : `${appConfig.apiUrl}${url}`
    
    if (token) {
      options.headers = {
        ...options.headers,
        'Authorization': `Bearer ${token}`
      }
    }

    let response = await fetch(fullUrl, options)

    // Si 401, tenter de rafraîchir le token
    if (response.status === 401 && token) {
      const refreshed = await refreshAccessToken()
      if (refreshed) {
        const newToken = localStorage.getItem(config.storageKeys.accessToken)
        options.headers['Authorization'] = `Bearer ${newToken}`
        response = await fetch(fullUrl, options)
      }
    }

    return response
  }, [appConfig.apiUrl, token, refreshAccessToken])

  // Récupérer le rôle de l'utilisateur pour l'app courante
  const getAppRole = useCallback(() => {
    if (!user || !user.apps) return null
    return user.apps[appConfig.appSlug] || null
  }, [user, appConfig.appSlug])

  // Vérifier si l'utilisateur a au moins le rôle spécifié
  const hasMinRole = useCallback((minRole) => {
    const roleHierarchy = { viewer: 1, user: 2, manager: 3, admin: 4 }
    const userRole = getAppRole()
    
    if (!userRole) return false
    
    return (roleHierarchy[userRole] || 0) >= (roleHierarchy[minRole] || 0)
  }, [user, getAppRole])

  // Force le rafraîchissement du token (utile après modification des droits)
  const forceRefreshToken = useCallback(async () => {
    console.log('🔄 Rafraîchissement forcé du token...')
    return await refreshAccessToken()
  }, [refreshAccessToken])

  // Value mémoïsée : sans useMemo, un nouvel objet à chaque render du provider
  // re-rend les 11 consommateurs de useAuth() en cascade (ex. chaque event SSE
  // qui touche un setState). Tous les champs fonction sont des useCallback
  // stables ; la liste de deps est EXHAUSTIVE — une dep oubliée figerait l'UI
  // sur un state périmé.
  const value = useMemo(() => ({
    user,
    token,
    isAuthenticated: !!user,
    // Boot en cours : restauration silencieuse ou vérification SSO —
    // les pages affichent un état « Connexion au Hub... » au lieu du
    // flash de l'écran de connexion.
    restoring,
    ssoChecking,
    login,
    logout,
    authFetch,
    getAppRole,
    hasMinRole,
    refreshAccessToken: forceRefreshToken,
    renewFromHub,
    // Messages
    unreadMessages,
    unreadCount,
    markMessageRead,
    markAllMessagesRead,
    // Bandeau messages actifs
    activeMessages,
    dismissMessage,
    dismissAllMessages,
  }), [
    user,
    token,
    restoring,
    ssoChecking,
    login,
    logout,
    authFetch,
    getAppRole,
    hasMinRole,
    forceRefreshToken,
    renewFromHub,
    unreadMessages,
    unreadCount,
    markMessageRead,
    markAllMessagesRead,
    activeMessages,
    dismissMessage,
    dismissAllMessages,
  ])

  return (
    <AuthContext.Provider value={value}>
      {children}
    </AuthContext.Provider>
  )
}

export function useAuth() {
  const context = useContext(AuthContext)
  if (!context) {
    throw new Error('useAuth must be used within an AuthProvider')
  }
  return context
}
