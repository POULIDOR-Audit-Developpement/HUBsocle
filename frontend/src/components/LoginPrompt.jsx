// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

import React from 'react'
import { useAuth } from '../context/AuthContext'

function LoginPrompt() {
  const { login } = useAuth()

  return (
    <div className="card login-prompt">
      <h2>Bienvenue !</h2>
      <p>Connectez-vous via le Hub pour tester les différents niveaux d'accès.</p>
      <button className="btn btn-primary" onClick={login}>
        Se connecter via le Hub
      </button>
    </div>
  )
}

export default LoginPrompt
