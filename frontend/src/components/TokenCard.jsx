// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 POULIDOR Audit & Développement (Valérian Poulidor)

import React, { useState } from 'react'
import { Check, Copy, KeyRound } from 'lucide-react'
import { useAuth } from '../context/AuthContext'

function TokenCard() {
  const { user, token } = useAuth()
  const [copied, setCopied] = useState(false)

  if (!user) return null

  const copyToken = () => {
    if (!token) return
    navigator.clipboard.writeText(token).then(() => {
      setCopied(true)
      setTimeout(() => setCopied(false), 2000)
    })
  }

  return (
    <div className="card">
      <div className="token-header">
        <h2><KeyRound className="hub-icon" aria-hidden="true" /> Token JWT</h2>
        <button
          className="btn btn-small btn-secondary"
          onClick={copyToken}
          disabled={!token}
        >
          {copied ? (
            <><Check className="hub-icon" aria-hidden="true" /> Copié</>
          ) : (
            <><Copy className="hub-icon" aria-hidden="true" /> Copier</>
          )}
        </button>
      </div>
      <div className="token-display">
        {JSON.stringify(user, null, 2)}
      </div>
    </div>
  )
}

export default TokenCard
