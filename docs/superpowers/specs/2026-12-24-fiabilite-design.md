# JIMPEE : version « fiabilité »

Statut : approuvé le 2026-12-24 (« Lancer les corrections »).

## But
JIMPEE est un remplaçant léger de Sonar, pour son auteur et ses amis. Ce qui existe déjà doit
marcher à tous les coups. Aucune nouvelle fonction, aucun changement d'apparence.

## Ce qui change
1. **Son continu.** Le mixage avance à exactement 100 blocs de 10 ms par seconde, et chaque flux
   s'aligne en douceur sur le rythme de sa carte son. Rien n'est jeté en usage normal.
2. **Appareils.** Un casque ou un micro rebranché repart seul en quelques secondes. S'il est absent,
   le son passe sur l'appareil physique par défaut, puis revient sur l'appareil choisi.
   Le Stream Mix n'est jamais redirigé vers un autre appareil.
3. **Réglages.** Une valeur manquante prend sa valeur par défaut, le reste est conservé. Un fichier
   illisible est mis de côté, jamais écrasé, et l'app le dit.
4. **Démarrage avec Windows.** Activé à la première installation, puis le choix fait dans l'app est respecté.
5. **Antibruit.** Quand DeepFilterNet3 n'est pas compilé dans l'app, le bouton s'appelle « RNNoise Boosted ».
6. **Mises à jour.** Pas de somme SHA-256 vérifiée, pas d'installation.
7. **Compilation.** Plus de chemin personnel dans le dépôt.

## Hors périmètre
Vrai DeepFilterNet3, nouvelles fonctions, refonte visuelle, pilote APO.

## Approches envisagées pour le son
- **Échéances fixes + lecteurs élastiques (retenu).** Même principe que la Soundboard ; un seul composant,
  testable sans Windows, qui absorbe aussi l'écart d'horloge entre appareils.
- Échéances fixes seules : corrige l'essentiel, mais il reste un saut toutes les quelques minutes.
- Mixage piloté par la sortie casque : pas de dérive sur cette sortie, mais fragile si le casque disparaît,
  et les autres flux auraient quand même besoin d'un alignement.

## Contraintes
- Code audio temps réel : pas d'allocation ajoutée par bloc.
- Un fichier de réglages 0.1.3 se charge sans perte.
- Interface en anglais, comme aujourd'hui.
- Le son réel et le rebranchement doivent être validés sur un PC Windows.
