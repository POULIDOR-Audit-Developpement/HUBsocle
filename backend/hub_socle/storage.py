"""
Gestionnaire de stockage de fichiers pour l'application.
Permet l'upload, le téléchargement et la gestion des fichiers associés aux données.
"""
import os
import aiofiles
import aiofiles.os
import hashlib
import mimetypes
from pathlib import Path
from datetime import datetime, timezone
from typing import Optional
from fastapi import UploadFile
import logging

from hub_socle.config import get_settings
from hub_socle.utils import human_readable_size

logger = logging.getLogger(__name__)
settings = get_settings()


class StorageManager:
    """
    Gestionnaire de fichiers asynchrone.
    Stocke les fichiers dans un répertoire configurable avec structure organisée.
    """
    
    def __init__(self, base_path: Optional[str] = None):
        self.base_path = Path(base_path or settings.UPLOADS_DIR)
        self._ensure_base_path()
    
    def _ensure_base_path(self):
        """Crée le répertoire de base s'il n'existe pas."""
        self.base_path.mkdir(parents=True, exist_ok=True)
        logger.info(f"📁 Storage initialisé: {self.base_path}")
    
    def _get_file_path(self, owner: str, filename: str, category: str = "general") -> Path:
        """
        Construit le chemin complet du fichier.
        Structure: uploads/{owner}/{category}/{filename}
        """
        safe_owner = self._sanitize_path(owner)
        safe_category = self._sanitize_path(category)
        safe_filename = self._sanitize_filename(filename)
        
        dir_path = self.base_path / safe_owner / safe_category
        dir_path.mkdir(parents=True, exist_ok=True)
        
        return dir_path / safe_filename
    
    def _sanitize_path(self, name: str) -> str:
        """Nettoie un nom de chemin pour éviter les injections."""
        return "".join(c for c in name if c.isalnum() or c in "-_.")[:100]
    
    def _sanitize_filename(self, filename: str) -> str:
        """Nettoie un nom de fichier."""
        # Garder l'extension
        name, ext = os.path.splitext(filename)
        safe_name = "".join(c for c in name if c.isalnum() or c in "-_.")[:200]
        safe_ext = "".join(c for c in ext if c.isalnum() or c == ".")[:10]
        return f"{safe_name}{safe_ext}"
    
    @staticmethod
    def compute_hash(data: bytes) -> str:
        """Calcule le hash SHA-256 des données."""
        return hashlib.sha256(data).hexdigest()
    
    @staticmethod
    def get_mime_type(filename: str) -> str:
        """Détermine le type MIME d'un fichier."""
        mime_type, _ = mimetypes.guess_type(filename)
        return mime_type or "application/octet-stream"
    
    async def save_file(
        self,
        file: UploadFile,
        owner: str,
        category: str = "general",
        custom_filename: Optional[str] = None
    ) -> dict:
        """
        Sauvegarde un fichier uploadé.
        
        Args:
            file: Fichier FastAPI UploadFile
            owner: Propriétaire du fichier (username)
            category: Catégorie/dossier de classement
            custom_filename: Nom personnalisé (optionnel)
        
        Returns:
            dict avec les métadonnées du fichier sauvegardé
        """
        filename = custom_filename or file.filename
        file_path = self._get_file_path(owner, filename, category)
        
        # Lire le contenu
        content = await file.read()
        file_size = len(content)
        file_hash = self.compute_hash(content)
        
        # Sauvegarder
        async with aiofiles.open(file_path, "wb") as f:
            await f.write(content)
        
        # Chemin relatif pour stockage en BDD
        relative_path = str(file_path.relative_to(self.base_path))
        
        logger.info(f"📥 Fichier sauvegardé: {relative_path} ({file_size} bytes)")
        
        return {
            "filename": filename,
            "original_filename": file.filename,
            "relative_path": relative_path,
            "absolute_path": str(file_path),
            "size": file_size,
            "hash": file_hash,
            "mime_type": self.get_mime_type(filename),
            "category": category,
            "owner": owner,
            "created_at": datetime.now(timezone.utc).isoformat()
        }
    
    async def save_bytes(
        self,
        data: bytes,
        filename: str,
        owner: str,
        category: str = "general"
    ) -> dict:
        """
        Sauvegarde des bytes directement (utile pour restore).
        
        Args:
            data: Données binaires
            filename: Nom du fichier
            owner: Propriétaire
            category: Catégorie
        
        Returns:
            dict avec les métadonnées
        """
        file_path = self._get_file_path(owner, filename, category)
        file_hash = self.compute_hash(data)
        
        async with aiofiles.open(file_path, "wb") as f:
            await f.write(data)
        
        relative_path = str(file_path.relative_to(self.base_path))
        
        return {
            "filename": filename,
            "relative_path": relative_path,
            "size": len(data),
            "hash": file_hash,
            "mime_type": self.get_mime_type(filename),
            "category": category,
            "owner": owner
        }
    
    async def read_file(self, relative_path: str) -> Optional[bytes]:
        """
        Lit un fichier depuis son chemin relatif.
        
        Args:
            relative_path: Chemin relatif depuis UPLOADS_DIR
        
        Returns:
            Contenu binaire ou None si non trouvé
        """
        file_path = (self.base_path / relative_path).resolve()
        
        # Vérifier que le chemin est bien dans base_path (sécurité) AVANT de vérifier l'existence
        try:
            file_path.relative_to(self.base_path.resolve())
        except ValueError:
            logger.error(f"🚨 Tentative d'accès hors du storage: {relative_path}")
            return None
        
        if not file_path.exists():
            logger.warning(f"⚠️ Fichier non trouvé: {relative_path}")
            return None
        
        async with aiofiles.open(file_path, "rb") as f:
            return await f.read()

    def resolve_path(self, relative_path: str) -> Optional[Path]:
        """
        Résout un chemin relatif en Path absolu SANS le charger en mémoire.

        Utilisé par le backup streaming : les binaires sont streamés vers
        l'archive par le compresseur, jamais lus intégralement en RAM.
        Mêmes gardes anti-traversée que read_file.

        Args:
            relative_path: Chemin relatif depuis UPLOADS_DIR

        Returns:
            Path absolu du fichier, ou None si hors storage / non trouvé
        """
        file_path = (self.base_path / relative_path).resolve()

        # Vérifier que le chemin est bien dans base_path (sécurité)
        try:
            file_path.relative_to(self.base_path.resolve())
        except ValueError:
            logger.error(f"🚨 Tentative d'accès hors du storage: {relative_path}")
            return None

        if not file_path.exists():
            logger.warning(f"⚠️ Fichier non trouvé: {relative_path}")
            return None

        return file_path

    async def import_file(
        self,
        src_path: str | Path,
        filename: str,
        owner: str,
        category: str = "general"
    ) -> dict:
        """
        Importe un fichier depuis le disque local (copie par chunks).

        RAM bornée : la source est copiée par chunks de 1 Mo vers la
        destination — jamais chargée intégralement en mémoire. Utilisé
        par le backup streaming (le ZIP est écrit sur disque puis importé).

        Args:
            src_path: Chemin source sur disque
            filename: Nom du fichier de destination
            owner: Propriétaire (ex. _system)
            category: Catégorie (ex. backups)

        Returns:
            dict avec les métadonnées (même contrat que save_bytes)
        """
        file_path = self._get_file_path(owner, filename, category)

        total_size = 0
        hash_obj = hashlib.sha256()
        async with aiofiles.open(file_path, "wb") as dst:
            with open(src_path, "rb") as src:
                while chunk := src.read(1024 * 1024):
                    await dst.write(chunk)
                    total_size += len(chunk)
                    hash_obj.update(chunk)

        relative_path = str(file_path.relative_to(self.base_path))

        return {
            "filename": filename,
            "relative_path": relative_path,
            "size": total_size,
            "hash": hash_obj.hexdigest(),
            "mime_type": self.get_mime_type(filename),
            "category": category,
            "owner": owner
        }
    
    async def delete_file(self, relative_path: str) -> bool:
        """
        Supprime un fichier.
        
        Args:
            relative_path: Chemin relatif depuis UPLOADS_DIR
        
        Returns:
            True si supprimé, False sinon
        """
        file_path = self.base_path / relative_path
        
        if not file_path.exists():
            return False
        
        try:
            await aiofiles.os.remove(file_path)
            logger.info(f"🗑️ Fichier supprimé: {relative_path}")
            return True
        except Exception as e:
            logger.error(f"❌ Erreur suppression {relative_path}: {e}")
            return False
    
    async def list_files(self, owner: Optional[str] = None, category: Optional[str] = None) -> list[dict]:
        """
        Liste les fichiers du storage.
        
        Args:
            owner: Filtrer par propriétaire
            category: Filtrer par catégorie
        
        Returns:
            Liste des fichiers avec métadonnées basiques
        """
        files = []
        
        if owner:
            search_path = self.base_path / self._sanitize_path(owner)
            if category:
                search_path = search_path / self._sanitize_path(category)
        else:
            search_path = self.base_path
        
        if not search_path.exists():
            return files
        
        for file_path in search_path.rglob("*"):
            if file_path.is_file():
                relative_path = str(file_path.relative_to(self.base_path))
                stat = file_path.stat()
                files.append({
                    "relative_path": relative_path,
                    "filename": file_path.name,
                    "size": stat.st_size,
                    "mime_type": self.get_mime_type(file_path.name),
                    "modified_at": datetime.fromtimestamp(stat.st_mtime).isoformat()
                })
        
        return files
    
    async def get_storage_stats(self) -> dict:
        """
        Calcule les statistiques du storage.
        Utile pour estimer la taille d'un backup.
        
        Returns:
            dict avec total_files, total_size, by_category, etc.
        """
        total_files = 0
        total_size = 0
        by_owner = {}
        by_category = {}
        by_mime_type = {}
        
        if not self.base_path.exists():
            return {
                "total_files": 0,
                "total_size": 0,
                "total_size_human": "0 B",
                "by_owner": {},
                "by_category": {},
                "by_mime_type": {}
            }
        
        for file_path in self.base_path.rglob("*"):
            if file_path.is_file():
                total_files += 1
                size = file_path.stat().st_size
                total_size += size
                
                # Extraire owner et category du chemin
                relative = file_path.relative_to(self.base_path)
                parts = relative.parts
                
                if len(parts) >= 1:
                    owner = parts[0]
                    by_owner[owner] = by_owner.get(owner, 0) + size
                
                if len(parts) >= 2:
                    category = parts[1]
                    by_category[category] = by_category.get(category, 0) + size
                
                mime = self.get_mime_type(file_path.name)
                by_mime_type[mime] = by_mime_type.get(mime, 0) + size
        
        return {
            "total_files": total_files,
            "total_size": total_size,
            "total_size_human": human_readable_size(total_size),
            "by_owner": by_owner,
            "by_category": by_category,
            "by_mime_type": by_mime_type
        }


# Instance globale
storage_manager = StorageManager()
