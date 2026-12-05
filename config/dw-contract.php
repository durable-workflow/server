<?php

return json_decode(
    file_get_contents(dirname(__DIR__).'/resources/server-environment-contract.json'),
    true,
    flags: JSON_THROW_ON_ERROR,
);
