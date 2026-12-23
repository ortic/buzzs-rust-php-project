<?php
enum Unit implements Named { case One; case Two; public function label(): string { return strtolower($this->name); } }
