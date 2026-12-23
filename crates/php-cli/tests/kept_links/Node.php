<?php
// Node and Leaf need each other: neither link is kept.
class Node { public function next(): ?Node { return null; } }
